//! Network stack - MikroOS
//!
//! Ethernet / ARP / IPv4 / ICMP / UDP / DHCP / DNS / SNTP live here; TCP is in
//! `net/tcp.rs` and IPv6 + ICMPv6 + Neighbor Discovery + SLAAC in
//! `net/ipv6.rs`.
//!
//! Receive model: every frame (NIC IRQ queue, netd injection, direct ring poll,
//! loopback) goes through ONE demultiplexer, `net_poll` → `net_input`, which
//! dispatches it to its consumer: ARP, the ICMP echo responder, TCP connection
//! state, bound UDP sockets, ND. Frames with no socket owner (DHCP replies,
//! DNS/NTP answers to probes, ICMP echo replies/errors) are parked in a small
//! time-bounded mailbox that the request/response helpers search with a
//! predicate. `net_poll` is driven by every network syscall step and, in the
//! background, by netd's per-tick IRQ wait (`netd_keepalive_on_wait`), so TCP
//! retransmissions and TIME_WAIT keep running while no app is in a syscall.

use alloc::vec::Vec;
use alloc::collections::VecDeque;
use alloc::string::String;
use spin::Mutex;
use lazy_static::lazy_static;

#[path = "net/tcp.rs"]
pub mod tcp;
#[path = "net/ipv6.rs"]
pub mod ipv6;
#[path = "net/selftest.rs"]
mod selftest;
#[path = "net/stats.rs"]
pub mod stats;
#[path = "net/ipv4frag.rs"]
pub mod ipv4frag;
#[path = "net/icmp.rs"]
pub mod icmp;
#[path = "net/unix.rs"]
pub mod unix;

/// MAC address type
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MacAddress(pub [u8; 6]);

impl MacAddress {
    pub const BROADCAST: MacAddress = MacAddress([0xff, 0xff, 0xff, 0xff, 0xff, 0xff]);
    pub const ZERO: MacAddress = MacAddress([0, 0, 0, 0, 0, 0]);
    
    pub fn new(bytes: [u8; 6]) -> Self {
        MacAddress(bytes)
    }
    
    pub fn to_string(&self) -> String {
        use core::fmt::Write;
        let mut s = String::new();
        for (i, b) in self.0.iter().enumerate() {
            if i > 0 { s.push(':'); }
            let _ = write!(s, "{:02x}", b);
        }
        s
    }
}

/// IPv4 address
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Ipv4Address(pub [u8; 4]);

impl Ipv4Address {
    pub const LOCALHOST: Ipv4Address = Ipv4Address([127, 0, 0, 1]);
    pub const BROADCAST: Ipv4Address = Ipv4Address([255, 255, 255, 255]);
    pub const ZERO: Ipv4Address = Ipv4Address([0, 0, 0, 0]);
    
    pub fn new(a: u8, b: u8, c: u8, d: u8) -> Self {
        Ipv4Address([a, b, c, d])
    }
    
    pub fn to_string(&self) -> String {
        use core::fmt::Write;
        let mut s = String::new();
        let _ = write!(s, "{}.{}.{}.{}", self.0[0], self.0[1], self.0[2], self.0[3]);
        s
    }
    
    pub fn from_str(s: &str) -> Option<Self> {
        let parts: Vec<&str> = s.split('.').collect();
        if parts.len() != 4 { return None; }
        let mut bytes = [0u8; 4];
        for (i, part) in parts.iter().enumerate() {
            bytes[i] = part.parse().ok()?;
        }
        Some(Ipv4Address(bytes))
    }
}

/// IPv6 address.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Ipv6Address(pub [u8; 16]);

impl Ipv6Address {
    pub const UNSPECIFIED: Ipv6Address = Ipv6Address([0; 16]);
    pub const LOOPBACK: Ipv6Address = Ipv6Address([0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 1]);

    pub fn is_unspecified(&self) -> bool {
        self.0 == [0; 16]
    }
    pub fn is_multicast(&self) -> bool {
        self.0[0] == 0xff
    }
    /// fe80::/10
    pub fn is_link_local(&self) -> bool {
        self.0[0] == 0xfe && self.0[1] & 0xc0 == 0x80
    }

    /// RFC 5952 text form (longest zero run compressed).
    pub fn to_string(&self) -> String {
        use core::fmt::Write;
        let w: [u16; 8] = core::array::from_fn(|i| u16::from_be_bytes([self.0[2 * i], self.0[2 * i + 1]]));
        let (mut best, mut best_len, mut i) = (8usize, 0usize, 0usize);
        while i < 8 {
            if w[i] == 0 {
                let st = i;
                while i < 8 && w[i] == 0 {
                    i += 1;
                }
                if i - st > best_len && i - st >= 2 {
                    best = st;
                    best_len = i - st;
                }
            } else {
                i += 1;
            }
        }
        let mut s = String::new();
        let mut i = 0;
        while i < 8 {
            if i == best {
                s.push_str("::");
                i += best_len;
                continue;
            }
            if !s.is_empty() && !s.ends_with(':') {
                s.push(':');
            }
            let _ = write!(s, "{:x}", w[i]);
            i += 1;
        }
        s
    }

    /// Parse the text form (with `::` compression; no embedded IPv4 / zone).
    pub fn from_str(s: &str) -> Option<Self> {
        let s = s.split('%').next()?;
        if s.is_empty() || !s.contains(':') {
            return None;
        }
        let parse_groups = |part: &str| -> Option<Vec<u16>> {
            if part.is_empty() {
                return Some(Vec::new());
            }
            part.split(':')
                .map(|g| if g.is_empty() || g.len() > 4 { None } else { u16::from_str_radix(g, 16).ok() })
                .collect()
        };
        let mut words = [0u16; 8];
        match s.find("::") {
            Some(pos) => {
                let head = parse_groups(&s[..pos])?;
                let tail = parse_groups(&s[pos + 2..])?;
                if head.len() + tail.len() > 7 {
                    return None;
                }
                words[..head.len()].copy_from_slice(&head);
                words[8 - tail.len()..].copy_from_slice(&tail);
            }
            None => {
                let all = parse_groups(s)?;
                if all.len() != 8 {
                    return None;
                }
                words.copy_from_slice(&all);
            }
        }
        let mut b = [0u8; 16];
        for (i, w) in words.iter().enumerate() {
            b[2 * i..2 * i + 2].copy_from_slice(&w.to_be_bytes());
        }
        Some(Ipv6Address(b))
    }
}

/// An IPv4 or IPv6 address.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum IpAddr {
    V4(Ipv4Address),
    V6(Ipv6Address),
}

impl IpAddr {
    pub fn is_v6(&self) -> bool {
        matches!(self, IpAddr::V6(_))
    }
    pub fn is_unspecified(&self) -> bool {
        match self {
            IpAddr::V4(a) => *a == Ipv4Address::ZERO,
            IpAddr::V6(a) => a.is_unspecified(),
        }
    }
    pub fn unspecified(v6: bool) -> Self {
        if v6 { IpAddr::V6(Ipv6Address::UNSPECIFIED) } else { IpAddr::V4(Ipv4Address::ZERO) }
    }
    /// 16-byte wire form (IPv4 in the first four bytes, as in `SockAddr`).
    pub fn to_bytes16(&self) -> [u8; 16] {
        match self {
            IpAddr::V4(a) => {
                let mut b = [0u8; 16];
                b[..4].copy_from_slice(&a.0);
                b
            }
            IpAddr::V6(a) => a.0,
        }
    }
    pub fn to_string(&self) -> String {
        match self {
            IpAddr::V4(a) => a.to_string(),
            IpAddr::V6(a) => a.to_string(),
        }
    }
}

/// Socket-layer errors (mapped to errnos by the syscall layer).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SockErr {
    /// Would block (the syscall layer retries or returns EAGAIN).
    Again,
    NotConn,
    IsConn,
    Reset,
    Refused,
    TimedOut,
    NetUnreach,
    BadSock,
    Inval,
    Pipe,
    MsgSize,
    AddrInUse,
    Io,
    /// ICMP host/network unreachable or time exceeded (EHOSTUNREACH).
    HostUnreach,
}

/// Ethernet frame header
#[derive(Debug, Clone)]
pub struct EthernetHeader {
    pub dest_mac: MacAddress,
    pub src_mac: MacAddress,
    pub ethertype: u16,
}

impl EthernetHeader {
    pub const ETHERTYPE_IPV4: u16 = 0x0800;
    pub const ETHERTYPE_ARP: u16 = 0x0806;
    pub const ETHERTYPE_IPV6: u16 = 0x86DD;
    pub const HEADER_SIZE: usize = 14;
}

/// IP packet header (simplified IPv4)
#[derive(Debug, Clone)]
pub struct Ipv4Header {
    pub version_ihl: u8,
    pub tos: u8,
    pub total_length: u16,
    pub identification: u16,
    pub flags_fragment: u16,
    pub ttl: u8,
    pub protocol: u8,
    pub checksum: u16,
    pub src_ip: Ipv4Address,
    pub dest_ip: Ipv4Address,
}

impl Ipv4Header {
    pub const PROTOCOL_ICMP: u8 = 1;
    pub const PROTOCOL_TCP: u8 = 6;
    pub const PROTOCOL_UDP: u8 = 17;
    pub const HEADER_SIZE: usize = 20;
    
    pub fn new(src: Ipv4Address, dest: Ipv4Address, protocol: u8, payload_len: usize) -> Self {
        Ipv4Header {
            version_ihl: 0x45, // IPv4, 5 words (20 bytes)
            tos: 0,
            total_length: (Self::HEADER_SIZE + payload_len) as u16,
            identification: 0,
            flags_fragment: 0x4000, // Don't fragment
            ttl: 64,
            protocol,
            checksum: 0,
            src_ip: src,
            dest_ip: dest,
        }
    }
    
    pub fn to_bytes(&self) -> Vec<u8> {
        let mut bytes = Vec::with_capacity(Self::HEADER_SIZE);
        bytes.push(self.version_ihl);
        bytes.push(self.tos);
        bytes.extend_from_slice(&self.total_length.to_be_bytes());
        bytes.extend_from_slice(&self.identification.to_be_bytes());
        bytes.extend_from_slice(&self.flags_fragment.to_be_bytes());
        bytes.push(self.ttl);
        bytes.push(self.protocol);
        bytes.extend_from_slice(&[0, 0]); // checksum placeholder
        bytes.extend_from_slice(&self.src_ip.0);
        bytes.extend_from_slice(&self.dest_ip.0);
        // Real IPv4 header checksum (one's-complement over the 20-byte header).
        let csum = IcmpHeader::calculate_checksum(&bytes);
        bytes[10] = (csum >> 8) as u8;
        bytes[11] = (csum & 0xff) as u8;
        bytes
    }
    
    /// Parse + validate a received IPv4 header: version 4, IHL >= 5, header and
    /// total_length within `data`, not a fragment, and a correct header checksum. Returns the
    /// header, its length in bytes, and the end of the IP packet (total_length,
    /// so trailing Ethernet padding/FCS is excluded).
    pub fn parse_validated(data: &[u8]) -> Option<(Self, usize, usize)> {
        let v = Self::parse_validated_any(data)?;
        // Fragments (MF set, or a nonzero fragment offset) are refused here: a
        // non-first fragment's payload would be misparsed as a UDP/TCP/ICMP
        // header. `ipv4_input` reassembles them first (`ipv4frag`).
        if v.0.flags_fragment & 0x3fff != 0 {
            return None;
        }
        Some(v)
    }

    /// `parse_validated` without the fragment check (the reassembly input).
    pub fn parse_validated_any(data: &[u8]) -> Option<(Self, usize, usize)> {
        let h = Self::from_bytes(data)?;
        if h.version_ihl >> 4 != 4 {
            return None;
        }
        let ihl = ((h.version_ihl & 0x0f) as usize) * 4;
        let total = h.total_length as usize;
        if ihl < Self::HEADER_SIZE || data.len() < ihl || total < ihl || total > data.len() {
            return None;
        }
        // One's-complement sum over a header with a correct checksum is 0xffff.
        if IcmpHeader::calculate_checksum(&data[..ihl]) != 0 {
            return None;
        }
        Some((h, ihl, total))
    }

    pub fn from_bytes(data: &[u8]) -> Option<Self> {
        if data.len() < Self::HEADER_SIZE { return None; }
        Some(Ipv4Header {
            version_ihl: data[0],
            tos: data[1],
            total_length: u16::from_be_bytes([data[2], data[3]]),
            identification: u16::from_be_bytes([data[4], data[5]]),
            flags_fragment: u16::from_be_bytes([data[6], data[7]]),
            ttl: data[8],
            protocol: data[9],
            checksum: u16::from_be_bytes([data[10], data[11]]),
            src_ip: Ipv4Address([data[12], data[13], data[14], data[15]]),
            dest_ip: Ipv4Address([data[16], data[17], data[18], data[19]]),
        })
    }
}

/// ICMP header (for ping)
#[derive(Debug, Clone)]
pub struct IcmpHeader {
    pub icmp_type: u8,
    pub code: u8,
    pub checksum: u16,
    pub identifier: u16,
    pub sequence: u16,
}

impl IcmpHeader {
    pub const ECHO_REQUEST: u8 = 8;
    pub const ECHO_REPLY: u8 = 0;
    pub const HEADER_SIZE: usize = 8;
    
    pub fn to_bytes(&self) -> Vec<u8> {
        let mut bytes = Vec::with_capacity(Self::HEADER_SIZE);
        bytes.push(self.icmp_type);
        bytes.push(self.code);
        bytes.extend_from_slice(&self.checksum.to_be_bytes());
        bytes.extend_from_slice(&self.identifier.to_be_bytes());
        bytes.extend_from_slice(&self.sequence.to_be_bytes());
        bytes
    }
    
    pub fn from_bytes(data: &[u8]) -> Option<Self> {
        if data.len() < Self::HEADER_SIZE { return None; }
        Some(IcmpHeader {
            icmp_type: data[0],
            code: data[1],
            checksum: u16::from_be_bytes([data[2], data[3]]),
            identifier: u16::from_be_bytes([data[4], data[5]]),
            sequence: u16::from_be_bytes([data[6], data[7]]),
        })
    }
    
    pub fn calculate_checksum(data: &[u8]) -> u16 {
        let mut sum: u32 = 0;
        let mut i = 0;
        while i < data.len() {
            let word = if i + 1 < data.len() {
                ((data[i] as u32) << 8) | (data[i + 1] as u32)
            } else {
                (data[i] as u32) << 8
            };
            sum = sum.wrapping_add(word);
            i += 2;
        }
        while sum >> 16 != 0 {
            sum = (sum & 0xffff) + (sum >> 16);
        }
        !sum as u16
    }
}

/// UDP header
#[derive(Debug, Clone)]
pub struct UdpHeader {
    pub src_port: u16,
    pub dest_port: u16,
    pub length: u16,
    pub checksum: u16,
}

impl UdpHeader {
    pub const HEADER_SIZE: usize = 8;
    
    pub fn to_bytes(&self) -> Vec<u8> {
        let mut bytes = Vec::with_capacity(Self::HEADER_SIZE);
        bytes.extend_from_slice(&self.src_port.to_be_bytes());
        bytes.extend_from_slice(&self.dest_port.to_be_bytes());
        bytes.extend_from_slice(&self.length.to_be_bytes());
        bytes.extend_from_slice(&self.checksum.to_be_bytes());
        bytes
    }
    
    pub fn from_bytes(data: &[u8]) -> Option<Self> {
        if data.len() < Self::HEADER_SIZE { return None; }
        Some(UdpHeader {
            src_port: u16::from_be_bytes([data[0], data[1]]),
            dest_port: u16::from_be_bytes([data[2], data[3]]),
            length: u16::from_be_bytes([data[4], data[5]]),
            checksum: u16::from_be_bytes([data[6], data[7]]),
        })
    }
}

/// TCP header
#[derive(Debug, Clone)]
pub struct TcpHeader {
    pub src_port: u16,
    pub dest_port: u16,
    pub seq_num: u32,
    pub ack_num: u32,
    pub data_offset_flags: u16,
    pub window: u16,
    pub checksum: u16,
    pub urgent_ptr: u16,
}

impl TcpHeader {
    pub const HEADER_SIZE: usize = 20;
    pub const FLAG_FIN: u16 = 0x001;
    pub const FLAG_SYN: u16 = 0x002;
    pub const FLAG_RST: u16 = 0x004;
    pub const FLAG_PSH: u16 = 0x008;
    pub const FLAG_ACK: u16 = 0x010;
    
    pub fn to_bytes(&self) -> Vec<u8> {
        let mut bytes = Vec::with_capacity(Self::HEADER_SIZE);
        bytes.extend_from_slice(&self.src_port.to_be_bytes());
        bytes.extend_from_slice(&self.dest_port.to_be_bytes());
        bytes.extend_from_slice(&self.seq_num.to_be_bytes());
        bytes.extend_from_slice(&self.ack_num.to_be_bytes());
        bytes.extend_from_slice(&self.data_offset_flags.to_be_bytes());
        bytes.extend_from_slice(&self.window.to_be_bytes());
        bytes.extend_from_slice(&self.checksum.to_be_bytes());
        bytes.extend_from_slice(&self.urgent_ptr.to_be_bytes());
        bytes
    }
    
    pub fn from_bytes(data: &[u8]) -> Option<Self> {
        if data.len() < Self::HEADER_SIZE { return None; }
        Some(TcpHeader {
            src_port: u16::from_be_bytes([data[0], data[1]]),
            dest_port: u16::from_be_bytes([data[2], data[3]]),
            seq_num: u32::from_be_bytes([data[4], data[5], data[6], data[7]]),
            ack_num: u32::from_be_bytes([data[8], data[9], data[10], data[11]]),
            data_offset_flags: u16::from_be_bytes([data[12], data[13]]),
            window: u16::from_be_bytes([data[14], data[15]]),
            checksum: u16::from_be_bytes([data[16], data[17]]),
            urgent_ptr: u16::from_be_bytes([data[18], data[19]]),
        })
    }
}

/// Network interface state
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum InterfaceState {
    Down,
    Up,
}

/// Network interface
pub struct NetworkInterface {
    pub name: String,
    pub mac: MacAddress,
    pub ip: Ipv4Address,
    pub netmask: Ipv4Address,
    pub gateway: Ipv4Address,
    pub state: InterfaceState,
    pub rx_packets: u64,
    pub tx_packets: u64,
    pub rx_bytes: u64,
    pub tx_bytes: u64,
    rx_queue: VecDeque<Vec<u8>>,
    tx_queue: VecDeque<Vec<u8>>,
}

impl NetworkInterface {
    pub fn new(name: &str, mac: MacAddress) -> Self {
        NetworkInterface {
            name: String::from(name),
            mac,
            ip: Ipv4Address::ZERO,
            netmask: Ipv4Address([255, 255, 255, 0]),
            gateway: Ipv4Address::ZERO,
            state: InterfaceState::Down,
            rx_packets: 0,
            tx_packets: 0,
            rx_bytes: 0,
            tx_bytes: 0,
            rx_queue: VecDeque::new(),
            tx_queue: VecDeque::new(),
        }
    }
    
    pub fn up(&mut self) {
        self.state = InterfaceState::Up;
    }
    
    pub fn down(&mut self) {
        self.state = InterfaceState::Down;
    }
    
    pub fn set_ip(&mut self, ip: Ipv4Address, netmask: Ipv4Address) {
        self.ip = ip;
        self.netmask = netmask;
    }
    
    pub fn receive_packet(&mut self, data: Vec<u8>) {
        self.rx_packets += 1;
        self.rx_bytes += data.len() as u64;
        self.rx_queue.push_back(data);
    }
    
    pub fn get_received(&mut self) -> Option<Vec<u8>> {
        self.rx_queue.pop_front()
    }
    
    pub fn send_packet(&mut self, data: Vec<u8>) {
        self.tx_packets += 1;
        self.tx_bytes += data.len() as u64;
        self.tx_queue.push_back(data);
    }
    
    pub fn get_pending_tx(&mut self) -> Option<Vec<u8>> {
        self.tx_queue.pop_front()
    }
}

/// Socket type
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SocketType {
    Raw,
    Udp,
    Tcp,
    /// AF_UNIX (local) socket; its state lives in `Socket::unix`.
    Unix,
}

/// Socket state
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SocketState {
    Closed,
    Listen,
    SynSent,
    SynReceived,
    Established,
    FinWait1,
    FinWait2,
    CloseWait,
    Closing,
    LastAck,
    TimeWait,
}

/// Network socket
pub struct Socket {
    pub id: u32,
    pub socket_type: SocketType,
    pub state: SocketState,
    /// AF_INET6 socket.
    pub v6: bool,
    pub local: IpAddr,
    pub local_port: u16,
    pub remote: IpAddr,
    pub remote_port: u16,
    /// UDP: received datagrams (bounded, drop-oldest).
    pub rx_buffer: VecDeque<Vec<u8>>,
    pub tx_buffer: VecDeque<Vec<u8>>,
    /// TCP control block (unused for UDP/Raw).
    pub tcb: tcp::Tcb,
    /// O_NONBLOCK: receive/accept/send report EAGAIN instead of blocking.
    pub nonblocking: bool,
    /// Blocking-receive timeout in ms (0 = forever).
    pub rcv_timeout_ms: u32,
    /// Tick at which the current blocking receive started waiting (0 = idle).
    pub wait_start: u64,
    /// Blocking-send timeout in ms (0 = forever; SO_SNDTIMEO).
    pub snd_timeout_ms: u32,
    /// Tick at which the current blocking send started waiting (0 = idle).
    pub snd_wait_start: u64,
    /// SO_REUSEADDR.
    pub reuse_addr: bool,
    /// IP TTL / hop limit for UDP datagrams (IP_TTL).
    pub ttl: u8,
    /// UDP: senders of the datagrams in `rx_buffer` (kept in lockstep).
    pub rx_from: VecDeque<(IpAddr, u16)>,
    /// Asynchronous error reported by ICMP (UDP: returned by the next
    /// receive / connected send; read and cleared by SO_ERROR).
    pub icmp_err: Option<SockErr>,
    /// Last ICMP error seen for this socket: (reporting router, type, code),
    /// read and cleared by `IP_RECVERR` (traceroute).
    pub last_icmp: Option<(Ipv4Address, u8, u8)>,
    /// Per-socket traffic counters (`net_stats(1, ..)`).
    pub stats: SockStats,
    /// AF_UNIX state (None for IP sockets).
    pub unix: Option<alloc::boxed::Box<unix::UnixState>>,
}

/// Per-socket traffic counters.
#[derive(Debug, Clone, Copy, Default)]
pub struct SockStats {
    pub rx_packets: u64,
    pub tx_packets: u64,
    pub rx_bytes: u64,
    pub tx_bytes: u64,
    pub drops: u64,
    pub retrans: u64,
}

impl Socket {
    pub fn new(id: u32, socket_type: SocketType) -> Self {
        Socket {
            id,
            socket_type,
            state: SocketState::Closed,
            v6: false,
            local: IpAddr::V4(Ipv4Address::ZERO),
            local_port: 0,
            remote: IpAddr::V4(Ipv4Address::ZERO),
            remote_port: 0,
            rx_buffer: VecDeque::new(),
            tx_buffer: VecDeque::new(),
            tcb: tcp::Tcb::new(),
            nonblocking: false,
            rcv_timeout_ms: 5000,
            wait_start: 0,
            snd_timeout_ms: 0,
            snd_wait_start: 0,
            reuse_addr: false,
            ttl: 64,
            rx_from: VecDeque::new(),
            icmp_err: None,
            last_icmp: None,
            stats: SockStats::default(),
            unix: None,
        }
    }

    pub fn bind(&mut self, addr: Ipv4Address, port: u16) {
        self.local = IpAddr::V4(addr);
        self.local_port = port;
    }

    pub fn connect(&mut self, addr: Ipv4Address, port: u16) {
        self.remote = IpAddr::V4(addr);
        self.remote_port = port;
        if self.socket_type == SocketType::Udp {
            self.state = SocketState::Established;
        }
    }
}

// ── Routing table ─────────────────────────────────────────────────────────────

#[derive(Debug, Clone)]
pub struct RouteEntry {
    pub destination: Ipv4Address,
    pub netmask:     Ipv4Address,
    pub gateway:     Ipv4Address,
    pub iface:       String,
    pub metric:      u32,
    pub flags:       RouteFlags,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RouteFlags(pub u8);
impl RouteFlags {
    pub const UP:      RouteFlags = RouteFlags(0x01);
    pub const GATEWAY: RouteFlags = RouteFlags(0x02);
    pub const HOST:    RouteFlags = RouteFlags(0x04);
    pub fn has(self, f: RouteFlags) -> bool { self.0 & f.0 != 0 }
    pub fn to_string(self) -> String {
        let mut s = String::new();
        if self.has(Self::UP)      { s.push('U'); }
        if self.has(Self::GATEWAY) { s.push('G'); }
        if self.has(Self::HOST)    { s.push('H'); }
        s
    }
}

// ── DNS cache entry ───────────────────────────────────────────────────────────

#[derive(Debug, Clone)]
pub struct DnsEntry {
    pub hostname: String,
    pub ip:       Ipv4Address,
    pub ttl:      u32,
    /// Tick at which the entry goes stale (0 = static alias, never expires).
    pub expires:  u64,
}

/// Upper bound on a cached answer's lifetime, whatever TTL the server claims.
const DNS_MAX_TTL_SECS: u32 = 3600;
/// Max DNS cache entries (expired, then soonest-to-expire, are evicted first).
const DNS_CACHE_CAP: usize = 64;
/// Max ARP cache entries (oldest evicted first).
const ARP_CACHE_CAP: usize = 64;

/// ARP entry
#[derive(Debug, Clone)]
pub struct ArpEntry {
    pub ip: Ipv4Address,
    pub mac: MacAddress,
    pub timestamp: u64,
}

/// Network stack state
pub struct NetworkStack {
    pub interfaces: Vec<NetworkInterface>,
    pub sockets: Vec<Socket>,
    pub arp_cache: Vec<ArpEntry>,
    pub routes: Vec<RouteEntry>,
    pub dns_cache: Vec<DnsEntry>,
    /// AAAA answers: (name, address or None = negative entry, expiry tick).
    pub dns6_cache: Vec<(String, Option<Ipv6Address>, u64)>,
    next_socket_id: u32,
    pub ping_sequence: u16,
    pub last_ping_reply: Option<(Ipv4Address, u16, u64)>, // (from, seq, time_ms)
    /// Recursive DNS resolver to query (learned via DHCP; defaults to the QEMU
    /// SLIRP forwarder at 10.0.2.3).
    pub dns_server: Ipv4Address,
    /// eth0's address came from a DHCP lease (false = configured manually).
    pub dhcp_managed: bool,
}

impl NetworkStack {
    pub fn new() -> Self {
        NetworkStack {
            interfaces: Vec::new(),
            sockets: Vec::new(),
            arp_cache: Vec::new(),
            routes: Vec::new(),
            dns_cache: Vec::new(),
            dns6_cache: Vec::new(),
            next_socket_id: 1,
            ping_sequence: 0,
            last_ping_reply: None,
            dns_server: Ipv4Address::new(10, 0, 2, 3),
            dhcp_managed: false,
        }
    }

    /// Allocate a random ephemeral source port (49152..=65535) not bound by any
    /// socket. Randomized so off-path attackers can't predict the port of a DNS
    /// query or TCP connection; bounded retry, then accept a (rare) collision.
    pub fn alloc_ephemeral_port(&mut self) -> u16 {
        let mut p = 49152;
        for _ in 0..16 {
            p = 49152 + (net_random64() % 16384) as u16;
            if !self.sockets.iter().any(|s| s.local_port == p) {
                break;
            }
        }
        p
    }
    
    pub fn add_interface(&mut self, iface: NetworkInterface) {
        self.interfaces.push(iface);
    }
    
    pub fn get_interface(&self, name: &str) -> Option<&NetworkInterface> {
        self.interfaces.iter().find(|i| i.name == name)
    }
    
    pub fn get_interface_mut(&mut self, name: &str) -> Option<&mut NetworkInterface> {
        self.interfaces.iter_mut().find(|i| i.name == name)
    }
    
    pub fn create_socket(&mut self, socket_type: SocketType) -> u32 {
        let id = self.next_socket_id;
        self.next_socket_id += 1;
        self.sockets.push(Socket::new(id, socket_type));
        id
    }
    
    pub fn get_socket(&self, id: u32) -> Option<&Socket> {
        self.sockets.iter().find(|s| s.id == id)
    }
    
    pub fn get_socket_mut(&mut self, id: u32) -> Option<&mut Socket> {
        self.sockets.iter_mut().find(|s| s.id == id)
    }
    
    pub fn close_socket(&mut self, id: u32) {
        self.sockets.retain(|s| s.id != id);
    }
    
    /// Send ICMP echo request (ping)
    pub fn send_ping(&mut self, dest: Ipv4Address) -> Option<u16> {
        // Find interface to use
        let iface = self.interfaces.iter_mut().find(|i| i.state == InterfaceState::Up)?;
        
        self.ping_sequence = self.ping_sequence.wrapping_add(1);
        let seq = self.ping_sequence;
        
        // Build ICMP packet
        let mut icmp_data = Vec::new();
        icmp_data.push(IcmpHeader::ECHO_REQUEST);
        icmp_data.push(0); // code
        icmp_data.extend_from_slice(&[0, 0]); // checksum placeholder
        icmp_data.extend_from_slice(&1234u16.to_be_bytes()); // identifier
        icmp_data.extend_from_slice(&seq.to_be_bytes()); // sequence
        
        // Add some data
        for i in 0..32 {
            icmp_data.push(i as u8);
        }
        
        // Calculate checksum
        let checksum = IcmpHeader::calculate_checksum(&icmp_data);
        icmp_data[2] = (checksum >> 8) as u8;
        icmp_data[3] = (checksum & 0xff) as u8;
        
        // Build IP packet
        let ip_header = Ipv4Header::new(iface.ip, dest, Ipv4Header::PROTOCOL_ICMP, icmp_data.len());
        let mut packet = ip_header.to_bytes();
        packet.extend(icmp_data);
        
        // No fabricated loopback reply: real pings (`ping_once`/`ping_step`)
        // go through the loopback TX→RX path and the kernel's echo responder.
        iface.send_packet(packet);
        Some(seq)
    }
    
    /// Process received packets
    pub fn process_received(&mut self) {
        for iface in &mut self.interfaces {
            while let Some(packet) = iface.get_received() {
                if packet.len() < Ipv4Header::HEADER_SIZE {
                    continue;
                }
                
                if let Some((ip_header, ihl, ip_end)) = Ipv4Header::parse_validated(&packet) {
                    let payload = &packet[ihl..ip_end];
                    
                    match ip_header.protocol {
                        Ipv4Header::PROTOCOL_ICMP => {
                            if let Some(icmp) = IcmpHeader::from_bytes(payload) {
                                if icmp.icmp_type == IcmpHeader::ECHO_REPLY {
                                    // Store ping reply info
                                    // In real implementation, calculate RTT
                                    let _ = (ip_header.src_ip, icmp.sequence);
                                }
                            }
                        }
                        Ipv4Header::PROTOCOL_UDP => {
                            if let Some(udp) = UdpHeader::from_bytes(payload) {
                                // Route to appropriate socket
                                let udp_payload = &payload[UdpHeader::HEADER_SIZE..];
                                for socket in &mut self.sockets {
                                    if socket.socket_type == SocketType::Udp
                                        && socket.local_port == udp.dest_port
                                        && udp_peer_ok(socket, IpAddr::V4(ip_header.src_ip), udp.src_port)
                                    {
                                        // Bounded queue: drop the oldest datagram when full
                                        // so a UDP flood can't exhaust kernel memory.
                                        while socket.rx_buffer.len() >= SOCKET_RX_CAP {
                                            socket.rx_buffer.pop_front();
                                            socket.rx_from.pop_front();
                                        }
                                        socket.rx_buffer.push_back(udp_payload.to_vec());
                                        socket.rx_from.push_back((IpAddr::V4(ip_header.src_ip), udp.src_port));
                                    }
                                }
                            }
                        }
                        Ipv4Header::PROTOCOL_TCP => {
                            // TCP handling would go here
                        }
                        _ => {}
                    }
                }
            }
        }
    }
}

lazy_static! {
    pub static ref NETWORK: Mutex<NetworkStack> = Mutex::new(NetworkStack::new());
}

// ── Extend NetworkStack ───────────────────────────────────────────────────────

impl NetworkStack {
    pub fn add_route(&mut self, entry: RouteEntry) {
        self.routes.push(entry);
    }

    pub fn remove_route(&mut self, destination: Ipv4Address) -> bool {
        let before = self.routes.len();
        self.routes.retain(|r| r.destination != destination);
        self.routes.len() < before
    }

    pub fn routes(&self) -> &[RouteEntry] {
        &self.routes
    }

    pub fn arp_entries(&self) -> &[ArpEntry] {
        &self.arp_cache
    }

    pub fn add_arp(&mut self, ip: Ipv4Address, mac: MacAddress) {
        let now = get_ticks();
        if let Some(e) = self.arp_cache.iter_mut().find(|e| e.ip == ip) {
            e.mac = mac;
            e.timestamp = now;
            return;
        }
        // Bounded cache: evict the oldest entry when full.
        if self.arp_cache.len() >= ARP_CACHE_CAP {
            if let Some(i) = (0..self.arp_cache.len()).min_by_key(|&i| self.arp_cache[i].timestamp) {
                self.arp_cache.remove(i);
            }
        }
        self.arp_cache.push(ArpEntry { ip, mac, timestamp: now });
    }

    pub fn remove_arp(&mut self, ip: Ipv4Address) -> bool {
        let before = self.arp_cache.len();
        self.arp_cache.retain(|e| e.ip != ip);
        self.arp_cache.len() < before
    }

    // ── DNS ──────────────────────────────────────────────────────────────────

    pub fn dns_lookup(&self, hostname: &str) -> Option<Ipv4Address> {
        // Check cache first (expired answers are misses).
        let now = get_ticks();
        if let Some(e) = self.dns_cache.iter().find(|e| e.hostname == hostname) {
            if e.expires == 0 || now < e.expires {
                return Some(e.ip);
            }
        }
        // Built-in well-known hosts
        match hostname {
            "localhost"   => Some(Ipv4Address::LOCALHOST),
            "gateway" | "router" => {
                self.routes.iter()
                    .find(|r| r.flags.has(RouteFlags::GATEWAY))
                    .map(|r| r.gateway)
            }
            _ => None,
        }
    }

    /// Add a static alias (never expires).
    pub fn dns_add(&mut self, hostname: &str, ip: Ipv4Address) {
        if let Some(e) = self.dns_cache.iter_mut().find(|e| e.hostname == hostname) {
            e.ip = ip;
            e.expires = 0;
            return;
        }
        self.dns_cache.push(DnsEntry { hostname: String::from(hostname), ip, ttl: 0, expires: 0 });
    }

    /// Cache a resolver answer for `ttl` seconds (capped at DNS_MAX_TTL_SECS).
    /// Static aliases are never overridden by a wire answer.
    pub fn dns_add_ttl(&mut self, hostname: &str, ip: Ipv4Address, ttl: u32) {
        let ttl = ttl.min(DNS_MAX_TTL_SECS);
        let now = get_ticks();
        let expires = now
            .saturating_add(crate::kernel::interrupts::ms_to_ticks(ttl as u64 * 1000))
            .max(1);
        if let Some(e) = self.dns_cache.iter_mut().find(|e| e.hostname == hostname) {
            if e.expires != 0 {
                e.ip = ip;
                e.ttl = ttl;
                e.expires = expires;
            }
            return;
        }
        if self.dns_cache.len() >= DNS_CACHE_CAP {
            self.dns_cache.retain(|e| e.expires == 0 || now < e.expires);
        }
        if self.dns_cache.len() >= DNS_CACHE_CAP {
            // Still full: drop the dynamic entry closest to expiry.
            let victim = (0..self.dns_cache.len())
                .filter(|&i| self.dns_cache[i].expires != 0)
                .min_by_key(|&i| self.dns_cache[i].expires);
            match victim {
                Some(i) => { self.dns_cache.remove(i); }
                None => return,
            }
        }
        self.dns_cache.push(DnsEntry { hostname: String::from(hostname), ip, ttl, expires });
    }

    pub fn dns_cache(&self) -> &[DnsEntry] {
        &self.dns_cache
    }

    // ── Socket helpers used by the kernel shell ───────────────────────────────

    pub fn open_tcp(&mut self, local_port: u16, remote_addr: Ipv4Address, remote_port: u16) -> u32 {
        let id = self.create_socket(SocketType::Tcp);
        if let Some(s) = self.get_socket_mut(id) {
            s.bind(Ipv4Address::ZERO, local_port);
            s.connect(remote_addr, remote_port);
        }
        id
    }

    pub fn listen_tcp(&mut self, port: u16) -> u32 {
        let id = self.create_socket(SocketType::Tcp);
        if let Some(s) = self.get_socket_mut(id) {
            s.bind(Ipv4Address::ZERO, port);
            s.state = SocketState::Listen;
        }
        id
    }

    pub fn open_udp(&mut self, local_port: u16, remote_addr: Ipv4Address, remote_port: u16) -> u32 {
        let id = self.create_socket(SocketType::Udp);
        if let Some(s) = self.get_socket_mut(id) {
            s.bind(Ipv4Address::ZERO, local_port);
            s.connect(remote_addr, remote_port);
        }
        id
    }

    pub fn socket_recv(&mut self, id: u32) -> Option<Vec<u8>> {
        if let Some(s) = self.get_socket_mut(id) {
            s.rx_from.pop_front();
            return s.rx_buffer.pop_front();
        }
        None
    }
}

// ── Initialize network subsystem ──────────────────────────────────────────────

/// Initialize network subsystem
pub fn init() {
    let mut network = NETWORK.lock();

    // Loopback
    let mut lo = NetworkInterface::new("lo", MacAddress::ZERO);
    lo.set_ip(Ipv4Address::LOCALHOST, Ipv4Address([255, 0, 0, 0]));
    lo.up();
    network.add_interface(lo);

    // Virtual ethernet (QEMU user-mode network: 10.0.2.0/24)
    let mut eth0 = NetworkInterface::new("eth0", MacAddress([0x52, 0x54, 0x00, 0x12, 0x34, 0x56]));
    eth0.set_ip(Ipv4Address::new(10, 0, 2, 15), Ipv4Address([255, 255, 255, 0]));
    eth0.gateway = Ipv4Address::new(10, 0, 2, 2);
    eth0.up();
    network.add_interface(eth0);

    // Default routing table
    network.add_route(RouteEntry {
        destination: Ipv4Address::LOCALHOST,
        netmask:     Ipv4Address([255, 0, 0, 0]),
        gateway:     Ipv4Address::ZERO,
        iface:       String::from("lo"),
        metric:      0,
        flags:       RouteFlags(RouteFlags::UP.0 | RouteFlags::HOST.0),
    });
    network.add_route(RouteEntry {
        destination: Ipv4Address::new(10, 0, 2, 0),
        netmask:     Ipv4Address([255, 255, 255, 0]),
        gateway:     Ipv4Address::ZERO,
        iface:       String::from("eth0"),
        metric:      0,
        flags:       RouteFlags(RouteFlags::UP.0),
    });
    network.add_route(RouteEntry {
        destination: Ipv4Address::ZERO,
        netmask:     Ipv4Address::ZERO,
        gateway:     Ipv4Address::new(10, 0, 2, 2),
        iface:       String::from("eth0"),
        metric:      100,
        flags:       RouteFlags(RouteFlags::UP.0 | RouteFlags::GATEWAY.0),
    });

    // The ARP cache starts empty: real MACs are learned via ARP request/reply
    // over the wire (no fabricated entries). Loopback maps to the null MAC.
    network.add_arp(Ipv4Address::LOCALHOST, MacAddress::ZERO);

    // Local name aliases only (factual for this host). External names resolve
    // via real DNS, which is not yet implemented — no fabricated answers.
    network.dns_add("localhost",   Ipv4Address::LOCALHOST);
    network.dns_add("gateway",     Ipv4Address::new(10, 0, 2, 2));
    network.dns_add("mikro.local", Ipv4Address::new(10, 0, 2, 15));
    drop(network);
    ipv6::init_lo();
}

// ── Helper free functions ─────────────────────────────────────────────────────

/// Resolve hostname → IP (checks NETWORK DNS cache, then parse as dotted-quad)
pub fn resolve_host(host: &str) -> Option<Ipv4Address> {
    if let Some(ip) = Ipv4Address::from_str(host) {
        return Some(ip);
    }
    // Cache / built-in aliases first (no wire traffic for known names).
    {
        let network = NETWORK.lock();
        if let Some(ip) = network.dns_lookup(host) {
            return Some(ip);
        }
    }
    // Cache miss: ask the real recursive resolver over UDP/53.
    dns_query(host)
}

/// Ping an address (returns sequence number)
pub fn ping(dest: &str) -> Result<u16, &'static str> {
    let addr = resolve_host(dest).ok_or("Unknown host")?;
    let mut network = NETWORK.lock();
    network.send_ping(addr).ok_or("No interface available")
}

/// Process received packets
pub fn check_ping_reply() -> bool {
    let mut network = NETWORK.lock();
    network.process_received();
    true
}

/// Get interface info for display: (name, mac, ip, netmask, gateway, up, rx_bytes, tx_bytes, rx_pkts, tx_pkts)
pub fn get_interface_info() -> Vec<(String, String, String, String, String, bool, u64, u64, u64, u64)> {
    let network = NETWORK.lock();
    network.interfaces.iter().map(|i| {
        (
            i.name.clone(),
            i.mac.to_string(),
            i.ip.to_string(),
            i.netmask.to_string(),
            i.gateway.to_string(),
            i.state == InterfaceState::Up,
            i.rx_bytes,
            i.tx_bytes,
            i.rx_packets,
            i.tx_packets,
        )
    }).collect()
}

// ── Real ARP + ICMP over the RTL8139 driver ───────────────────────────────────
//
// These functions speak to the actual NIC (no in-RAM queue simulation): they
// build real Ethernet frames, hand them to the bus-mastering driver, and poll
// the RX ring for genuine replies from the network (QEMU SLIRP / wire).

use crate::drivers::rtl8139;
use crate::kernel::interrupts::get_ticks;

/// Transmit a frame through the NIC and account it against eth0's counters.
/// IPv4 frames addressed to this host (127.0.0.0/8 or one of our interface
/// addresses) never touch the wire: they are looped back into the RX path.
pub(crate) fn nic_tx(frame: &[u8]) -> bool {
    if let Some(dst) = frame_ipv4_dst(frame) {
        if is_local_addr(dst) {
            return lo_deliver(frame);
        }
    }
    if frame.len() >= 54 && u16::from_be_bytes([frame[12], frame[13]]) == EthernetHeader::ETHERTYPE_IPV6 {
        let mut d = [0u8; 16];
        d.copy_from_slice(&frame[38..54]);
        if ipv6::is_local6(Ipv6Address(d)) {
            return lo_deliver(frame);
        }
    }
    let ok = rtl8139::send_frame(frame);
    if ok {
        let mut net = NETWORK.lock();
        if let Some(i) = net.get_interface_mut("eth0") {
            i.tx_packets += 1;
            i.tx_bytes += frame.len() as u64;
        }
    }
    ok
}

// ── Interrupt-driven RX (R6-P4) ───────────────────────────────────────────────
// The NIC interrupt handler drains the ring into RX_QUEUE (so RX is delivered even
// when no kernel net op is polling — idle RX delivery). nic_rx() consumes from the
// queue first, falling back to a direct ring poll for anything the IRQ didn't get.
const RX_QUEUE_CAP: usize = 64;
/// Per-socket receive-queue depth cap. Inbound datagrams delivered to a bound
/// socket faster than the app reads them are bounded here (drop-oldest) so a peer
/// flooding a bound UDP port cannot grow the kernel heap without limit — an
/// unauthenticated remote memory-exhaustion DoS. Mirrors `RX_QUEUE_CAP`.
const SOCKET_RX_CAP: usize = 64;
lazy_static! {
    static ref RX_QUEUE: Mutex<VecDeque<Vec<u8>>> = Mutex::new(VecDeque::new());
}
static RX_VIA_IRQ: core::sync::atomic::AtomicU64 = core::sync::atomic::AtomicU64::new(0);
static RX_VIA_POLL: core::sync::atomic::AtomicU64 = core::sync::atomic::AtomicU64::new(0);

// ── netd RX ownership (R6-P5) ─────────────────────────────────────────────────
// Once netd declares ownership, it becomes the *sole* drainer of the NIC ring: the
// IRQ handler only wakes it (does not drain), the kernel net ops stop polling the
// ring, and netd feeds them via SYS_NET_INJECT → RX_QUEUE. A watchdog reclaims RX
// for the kernel if netd goes silent (crash/hang), so a dead netd can't kill the
// network. netd refreshes its liveness on every drain/inject (NETD_LAST_TICK).
static NETD_OWNS_RX: core::sync::atomic::AtomicBool = core::sync::atomic::AtomicBool::new(false);
static NETD_LAST_TICK: core::sync::atomic::AtomicU64 = core::sync::atomic::AtomicU64::new(0);
static RX_VIA_INJECT: core::sync::atomic::AtomicU64 = core::sync::atomic::AtomicU64::new(0);
/// Reclaim RX for the kernel if netd hasn't pumped within this many timer ticks.
const NETD_WATCHDOG_TICKS: u64 = 200; // ~2s at 100 Hz

#[inline]
fn now_ticks() -> u64 {
    crate::kernel::interrupts::TICKS.load(core::sync::atomic::Ordering::Relaxed)
}

/// 64 random bits for protocol identifiers (DNS ids, DHCP xids, TCP ISNs,
/// ephemeral ports) from the kernel CSPRNG (`kernel::rng`, ChaCha20 DRBG), so
/// values aren't predictable off-path.
fn net_random64() -> u64 {
    crate::kernel::rng::next_u64()
}

/// True iff netd currently owns the RX ring *and* is alive (recent activity). When
/// this is false the kernel drains the ring itself (boot, or netd-down watchdog).
pub fn netd_owns_rx() -> bool {
    use core::sync::atomic::Ordering::Relaxed;
    NETD_OWNS_RX.load(Relaxed)
        && now_ticks().saturating_sub(NETD_LAST_TICK.load(Relaxed)) < NETD_WATCHDOG_TICKS
}

/// netd declares itself the RX pump (called from SYS_NET_OWN_RX).
pub fn netd_take_rx() {
    NETD_LAST_TICK.store(now_ticks(), core::sync::atomic::Ordering::Relaxed);
    NETD_OWNS_RX.store(true, core::sync::atomic::Ordering::Relaxed);
    crate::serial_println!("[netd-rx] netd now owns the NIC RX ring (kernel ops fed via injection)");
}

/// Mark netd alive (called whenever it drains or injects).
pub fn netd_heartbeat() {
    NETD_LAST_TICK.store(now_ticks(), core::sync::atomic::Ordering::Relaxed);
}

/// Keep netd's RX-owner liveness fresh while it legitimately *blocks* waiting for the
/// next RX event. `SYS_IRQ_WAIT` re-runs every tick under `SYS_RETRY`, so an idle-but-
/// alive netd refreshes here each tick; a crashed netd stops re-running and goes stale,
/// letting the watchdog reclaim RX. Only the NIC RX line (11), only while owning.
pub fn netd_keepalive_on_wait(irq: u64) {
    if irq == 11 && NETD_OWNS_RX.load(core::sync::atomic::Ordering::Relaxed) {
        NETD_LAST_TICK.store(now_ticks(), core::sync::atomic::Ordering::Relaxed);
    }
    if irq == 11 {
        // netd re-runs this wait every tick: use it as the stack's background
        // clock (deliver queued frames, TCP retransmit/TIME_WAIT, ND timers).
        net_background_tick();
    }
}

/// netd hands a drained frame back to the in-kernel stack (SYS_NET_INJECT).
pub fn rx_inject(frame: Vec<u8>) {
    netd_heartbeat();
    RX_VIA_INJECT.fetch_add(1, core::sync::atomic::Ordering::Relaxed);
    let _ = x86_64::instructions::interrupts::without_interrupts(|| {
        let mut q = RX_QUEUE.lock();
        if q.len() >= RX_QUEUE_CAP {
            q.pop_front();
        }
        q.push_back(frame);
    });
    net_background_tick();
}

/// RX delivery counters: (via IRQ-drain, via poll-fallback, via netd-injection).
pub fn rx_counters() -> (u64, u64, u64) {
    use core::sync::atomic::Ordering::Relaxed;
    (RX_VIA_IRQ.load(Relaxed), RX_VIA_POLL.load(Relaxed), RX_VIA_INJECT.load(Relaxed))
}

/// Called from the NIC interrupt handler for each frame it drains: deliver to netd
/// (mirror + RX event) and queue it for the kernel net stack. **Never blocks** — both
/// the mirror (try_lock) and the queue (try_lock) are best-effort in interrupt context.
pub fn rx_irq_deliver(frame: Vec<u8>) {
    crate::kernel::syscall::netd_mirror_rx(&frame);
    crate::kernel::irq_msg::on_irq(11);
    RX_VIA_IRQ.fetch_add(1, core::sync::atomic::Ordering::Relaxed);
    if let Some(mut q) = RX_QUEUE.try_lock() {
        if q.len() >= RX_QUEUE_CAP {
            q.pop_front();
        }
        q.push_back(frame);
    }
}

// ── Central receive demultiplexer ─────────────────────────────────────────────

static POLL_BUSY: core::sync::atomic::AtomicBool = core::sync::atomic::AtomicBool::new(false);
static LAST_BG_TICK: core::sync::atomic::AtomicU64 = core::sync::atomic::AtomicU64::new(0);

/// Drain pending frames (loopback + NIC) through the demultiplexer, then run
/// the protocol timers. Cheap when idle; safe to call from any syscall context
/// (re-entrant / concurrent calls return immediately).
pub fn net_poll() {
    use core::sync::atomic::Ordering;
    if POLL_BUSY.swap(true, Ordering::Acquire) {
        return;
    }
    for _ in 0..128 {
        match nic_rx_raw() {
            Some((f, lo)) => {
                crate::kernel::rng::add_entropy(f.len() as u64);
                net_input(&f, lo);
            }
            None => break,
        }
    }
    let now = get_ticks();
    tcp::tcp_timers(now);
    ipv6::nd_timers(now);
    neigh_wait_expire(now);
    ipv4frag::expire(now);
    POLL_BUSY.store(false, Ordering::Release);
}

/// At most once per tick, from netd's wait loop / injection path.
fn net_background_tick() {
    use core::sync::atomic::Ordering;
    let now = now_ticks();
    if LAST_BG_TICK.swap(now, Ordering::Relaxed) == now {
        return;
    }
    net_poll();
}

/// Dispatch one received Ethernet frame.
fn net_input(frame: &[u8], from_lo: bool) {
    if frame.len() < EthernetHeader::HEADER_SIZE {
        return;
    }
    match u16::from_be_bytes([frame[12], frame[13]]) {
        EthernetHeader::ETHERTYPE_ARP => arp_handle(frame),
        EthernetHeader::ETHERTYPE_IPV4 => ipv4_input(frame, from_lo),
        EthernetHeader::ETHERTYPE_IPV6 => ipv6::ipv6_input(frame, from_lo),
        _ => {}
    }
}

// ── Mailbox: frames awaiting a request/response helper ────────────────────────

const MAILBOX_CAP: usize = 32;
static MAILBOX: Mutex<VecDeque<(u64, Vec<u8>)>> = Mutex::new(VecDeque::new());

fn mailbox_ttl() -> u64 {
    crate::kernel::interrupts::ms_to_ticks(5000)
}

/// Park a frame nobody consumed (bounded, drop-oldest, expires after 5 s).
pub(crate) fn mailbox_put(frame: &[u8]) {
    let now = get_ticks();
    let mut mb = MAILBOX.lock();
    while let Some(&(t, _)) = mb.front() {
        if now.wrapping_sub(t) > mailbox_ttl() || mb.len() >= MAILBOX_CAP {
            mb.pop_front();
        } else {
            break;
        }
    }
    mb.push_back((now, frame.to_vec()));
}

/// Remove and return the first parked frame matching `pred`.
fn mailbox_take(pred: impl Fn(&[u8]) -> bool) -> Option<Vec<u8>> {
    let mut mb = MAILBOX.lock();
    let i = mb.iter().position(|(_, f)| pred(f))?;
    mb.remove(i).map(|(_, f)| f)
}

/// Poll the stack once and look for a matching parked frame.
fn poll_take(pred: impl Fn(&[u8]) -> bool) -> Option<Vec<u8>> {
    net_poll();
    mailbox_take(pred)
}

/// Next raw frame: the loopback queue first, then the NIC (IRQ queue, netd
/// injection, or a direct ring poll). Returns (frame, came_from_loopback).
fn nic_rx_raw() -> Option<(Vec<u8>, bool)> {
    if let Some(f) = x86_64::instructions::interrupts::without_interrupts(|| LO_QUEUE.lock().pop_front()) {
        return Some((f, true));
    }
    nic_rx_wire().map(|f| (f, false))
}

/// Receive one frame from the NIC, accounting it against eth0's counters.
fn nic_rx_wire() -> Option<Vec<u8>> {
    // 1. A frame delivered to the kernel queue — by the IRQ handler (kernel-owned RX)
    //    or by netd injection (netd-owned RX). Pop with interrupts off so the IRQ can't
    //    reenter and contend on the same CPU.
    let queued = x86_64::instructions::interrupts::without_interrupts(|| RX_QUEUE.lock().pop_front());
    if let Some(f) = queued {
        let mut net = NETWORK.lock();
        if let Some(i) = net.get_interface_mut("eth0") {
            i.rx_packets += 1;
            i.rx_bytes += f.len() as u64;
        }
        return Some(f);
    }

    // 2. When netd owns RX (and is alive), it is the sole ring drainer — don't poll
    //    here; the frame will arrive via injection. The watchdog in `netd_owns_rx`
    //    flips this back to direct draining if netd goes silent.
    if netd_owns_rx() {
        return None;
    }

    // 3. Kernel-owned RX: drain the ring directly and deliver to netd too.
    let frame = rtl8139::poll_recv();
    if let Some(ref f) = frame {
        crate::kernel::syscall::netd_mirror_rx(f);
        crate::kernel::irq_msg::on_irq(11);
        RX_VIA_POLL.fetch_add(1, core::sync::atomic::Ordering::Relaxed);
        let mut net = NETWORK.lock();
        if let Some(i) = net.get_interface_mut("eth0") {
            i.rx_packets += 1;
            i.rx_bytes += f.len() as u64;
        }
    }
    frame
}

/// Overwrite eth0's MAC with the card's burned-in hardware address.
pub fn set_eth0_mac(mac: MacAddress) {
    {
        let mut net = NETWORK.lock();
        if let Some(iface) = net.interfaces.iter_mut().find(|i| i.name == "eth0") {
            iface.mac = mac;
        }
    }
    // IPv6: link-local address from the MAC, then router discovery (needs the
    // NIC's multicast filter open for RA / NS / NA).
    rtl8139::accept_all_multicast();
    ipv6::init_eth(mac);
}

fn eth0_params() -> Option<(MacAddress, Ipv4Address, Ipv4Address, Ipv4Address)> {
    let net = NETWORK.lock();
    let i = net.interfaces.iter().find(|i| i.name == "eth0")?;
    Some((i.mac, i.ip, i.netmask, i.gateway))
}

/// eth0's IPv4 configuration (ip, netmask, gateway, dns) as raw octets — exposed so
/// the Ring-3 net daemon can learn its L3 config (R6 netd stack move). DNS is the
/// stack's DHCP-learned recursive resolver.
pub fn eth0_ipv4_config() -> ([u8; 4], [u8; 4], [u8; 4], [u8; 4]) {
    let net = NETWORK.lock();
    let dns = net.dns_server.0;
    match net.interfaces.iter().find(|i| i.name == "eth0") {
        Some(i) => (i.ip.0, i.netmask.0, i.gateway.0, dns),
        None => ([0; 4], [0; 4], [0; 4], dns),
    }
}

fn same_subnet(a: Ipv4Address, b: Ipv4Address, mask: Ipv4Address) -> bool {
    (0..4).all(|i| a.0[i] & mask.0[i] == b.0[i] & mask.0[i])
}

#[inline]
fn ip_u32(a: Ipv4Address) -> u32 {
    u32::from_be_bytes(a.0)
}

/// 127.0.0.0/8.
#[inline]
pub fn is_loopback(a: Ipv4Address) -> bool {
    a.0[0] == 127
}

/// True if `a` is an address of this host: loopback, or the (non-zero) address
/// of any configured interface. Takes the NETWORK lock — don't call with it held.
pub fn is_local_addr(a: Ipv4Address) -> bool {
    if is_loopback(a) {
        return true;
    }
    if a == Ipv4Address::ZERO {
        return false;
    }
    NETWORK.lock().interfaces.iter().any(|i| i.ip == a)
}

/// Destination IPv4 address of an Ethernet/IPv4 frame (None for non-IPv4).
fn frame_ipv4_dst(frame: &[u8]) -> Option<Ipv4Address> {
    if frame.len() < EthernetHeader::HEADER_SIZE + Ipv4Header::HEADER_SIZE
        || u16::from_be_bytes([frame[12], frame[13]]) != EthernetHeader::ETHERTYPE_IPV4
    {
        return None;
    }
    Some(Ipv4Address([frame[30], frame[31], frame[32], frame[33]]))
}

// ── Loopback (lo) ─────────────────────────────────────────────────────────────
//
// A real TX→RX path: frames for 127.0.0.0/8 or our own address are queued here
// by `nic_tx` instead of hitting the NIC, and `nic_rx` serves this queue before
// the wire, so they run through exactly the same input stage and protocol
// demultiplexing as received traffic.

const LO_QUEUE_CAP: usize = 64;
lazy_static! {
    static ref LO_QUEUE: Mutex<VecDeque<Vec<u8>>> = Mutex::new(VecDeque::new());
}

fn lo_deliver(frame: &[u8]) -> bool {
    x86_64::instructions::interrupts::without_interrupts(|| {
        let mut q = LO_QUEUE.lock();
        if q.len() >= LO_QUEUE_CAP {
            q.pop_front();
        }
        q.push_back(frame.to_vec());
    });
    let mut net = NETWORK.lock();
    if let Some(i) = net.get_interface_mut("lo") {
        i.tx_packets += 1;
        i.tx_bytes += frame.len() as u64;
        i.rx_packets += 1;
        i.rx_bytes += frame.len() as u64;
    }
    true
}

// ── Output routing (longest-prefix match) ─────────────────────────────────────

/// The output decision for one destination.
#[derive(Debug, Clone, Copy)]
pub struct OutRoute {
    /// Destination is this host: deliver over loopback, no ARP, no wire.
    pub local: bool,
    pub src_mac: MacAddress,
    /// Source address to use (127.0.0.1 for loopback destinations).
    pub src_ip: Ipv4Address,
    /// The IP whose MAC the frame is addressed to (the gateway or the host).
    pub next_hop: Ipv4Address,
}

/// Choose the route for `dst`: local delivery for our own addresses, else the
/// longest-prefix match in the routing table (ties → lowest metric). The
/// route's interface must be Up. Returns None for "network unreachable".
pub fn route_output(dst: Ipv4Address) -> Option<OutRoute> {
    let net = NETWORK.lock();
    let eth0 = net.interfaces.iter().find(|i| i.name == "eth0");
    let eth_mac = eth0.map(|i| i.mac).unwrap_or(MacAddress::ZERO);
    if is_loopback(dst) {
        return Some(OutRoute { local: true, src_mac: eth_mac, src_ip: Ipv4Address::LOCALHOST, next_hop: dst });
    }
    if dst != Ipv4Address::ZERO && net.interfaces.iter().any(|i| i.ip == dst) {
        return Some(OutRoute { local: true, src_mac: eth_mac, src_ip: dst, next_hop: dst });
    }
    let d = ip_u32(dst);
    let mut best: Option<&RouteEntry> = None;
    for r in net.routes.iter() {
        if !r.flags.has(RouteFlags::UP) {
            continue;
        }
        let m = ip_u32(r.netmask);
        if d & m != ip_u32(r.destination) & m {
            continue;
        }
        best = match best {
            None => Some(r),
            Some(b) => {
                let (bl, rl) = (ip_u32(b.netmask).count_ones(), m.count_ones());
                if rl > bl || (rl == bl && r.metric < b.metric) { Some(r) } else { Some(b) }
            }
        };
    }
    let r = best?;
    let iface = net.interfaces.iter().find(|i| i.name == r.iface)?;
    if iface.state != InterfaceState::Up {
        return None;
    }
    if r.iface == "lo" {
        return Some(OutRoute { local: true, src_mac: eth_mac, src_ip: Ipv4Address::LOCALHOST, next_hop: dst });
    }
    let next_hop = if r.flags.has(RouteFlags::GATEWAY) && r.gateway != Ipv4Address::ZERO {
        r.gateway
    } else {
        dst
    };
    Some(OutRoute { local: false, src_mac: iface.mac, src_ip: iface.ip, next_hop })
}

/// Destination MAC for a route, resolving ARP on the wire if needed (blocking).
fn route_mac_blocking(r: &OutRoute) -> Option<MacAddress> {
    if r.local {
        return Some(r.src_mac);
    }
    if !rtl8139::is_up() {
        return None;
    }
    arp_resolve(r.next_hop)
}

/// Add a static route. `mask` must be contiguous; host bits of `dest` are
/// cleared. A gateway, if given, must be on-link for `iface`. Errors with a
/// short reason on invalid input or a duplicate (dest, mask).
pub fn route_add(dest: Ipv4Address, mask: Ipv4Address, gw: Ipv4Address, iface: &str, metric: u32) -> Result<(), &'static str> {
    let m = ip_u32(mask);
    if m != 0 && m.leading_ones() + m.trailing_zeros() != 32 {
        return Err("netmask not contiguous");
    }
    let dest = Ipv4Address((ip_u32(dest) & m).to_be_bytes());
    let mut net = NETWORK.lock();
    let (if_ip, if_mask) = match net.interfaces.iter().find(|i| i.name == iface) {
        Some(i) => (i.ip, i.netmask),
        None => return Err("no such interface"),
    };
    if gw != Ipv4Address::ZERO && iface != "lo" && !same_subnet(gw, if_ip, if_mask) {
        return Err("gateway not on-link");
    }
    if net.routes.iter().any(|r| r.destination == dest && r.netmask == mask) {
        return Err("route exists");
    }
    if net.routes.len() >= 64 {
        return Err("routing table full");
    }
    let mut flags = RouteFlags::UP.0;
    if gw != Ipv4Address::ZERO {
        flags |= RouteFlags::GATEWAY.0;
    }
    if m == u32::MAX {
        flags |= RouteFlags::HOST.0;
    }
    net.add_route(RouteEntry {
        destination: dest,
        netmask: mask,
        gateway: gw,
        iface: String::from(iface),
        metric,
        flags: RouteFlags(flags),
    });
    Ok(())
}

/// Delete the route with exactly this (destination, netmask). Returns true if
/// one was removed.
pub fn route_del(dest: Ipv4Address, mask: Ipv4Address) -> bool {
    let dest = Ipv4Address((ip_u32(dest) & ip_u32(mask)).to_be_bytes());
    let mut net = NETWORK.lock();
    let before = net.routes.len();
    net.routes.retain(|r| !(r.destination == dest && r.netmask == mask));
    net.routes.len() < before
}

/// Re-point eth0's connected-subnet route and the default route after its
/// address changed (DHCP lease or static config). Other routes are untouched.
fn refresh_eth0_routes(
    net: &mut NetworkStack,
    old_ip: Ipv4Address,
    old_mask: Ipv4Address,
    ip: Ipv4Address,
    mask: Ipv4Address,
    gw: Ipv4Address,
) {
    let old_net = Ipv4Address((ip_u32(old_ip) & ip_u32(old_mask)).to_be_bytes());
    let new_net = Ipv4Address((ip_u32(ip) & ip_u32(mask)).to_be_bytes());
    match net.routes.iter_mut().find(|r| {
        r.iface == "eth0" && !r.flags.has(RouteFlags::GATEWAY) && r.destination == old_net && r.netmask == old_mask
    }) {
        Some(r) => {
            r.destination = new_net;
            r.netmask = mask;
        }
        None => net.add_route(RouteEntry {
            destination: new_net,
            netmask: mask,
            gateway: Ipv4Address::ZERO,
            iface: String::from("eth0"),
            metric: 0,
            flags: RouteFlags::UP,
        }),
    }
    let is_default = |r: &RouteEntry| r.destination == Ipv4Address::ZERO && r.netmask == Ipv4Address::ZERO;
    if gw == Ipv4Address::ZERO {
        net.routes.retain(|r| !is_default(r));
    } else if let Some(r) = net.routes.iter_mut().find(|r| is_default(r)) {
        r.gateway = gw;
        r.flags = RouteFlags(RouteFlags::UP.0 | RouteFlags::GATEWAY.0);
    } else {
        net.add_route(RouteEntry {
            destination: Ipv4Address::ZERO,
            netmask: Ipv4Address::ZERO,
            gateway: gw,
            iface: String::from("eth0"),
            metric: 100,
            flags: RouteFlags(RouteFlags::UP.0 | RouteFlags::GATEWAY.0),
        });
    }
}

// ── Inbound packet filter (firewall primitives) ───────────────────────────────
//
// An ordered rule list evaluated on every inbound IPv4 packet (wire and
// loopback) before protocol demultiplexing. First match wins; no match =
// accept (default-allow). A rule matches on protocol (0 = any), destination
// port range (TCP/UDP only; 0..0 = any) and source prefix.

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FwRule {
    /// true = drop, false = accept.
    pub drop: bool,
    /// IP protocol number (1 ICMP, 6 TCP, 17 UDP), 0 = any.
    pub proto: u8,
    /// Destination port range, inclusive. (0, 0) = any port.
    pub port_lo: u16,
    pub port_hi: u16,
    pub src: Ipv4Address,
    /// Source prefix length 0..=32 (0 = any source).
    pub src_prefix: u8,
    pub hits: u64,
}

pub const FW_MAX_RULES: usize = 64;
static FW_RULES: Mutex<Vec<FwRule>> = Mutex::new(Vec::new());
static FW_DROPS: core::sync::atomic::AtomicU64 = core::sync::atomic::AtomicU64::new(0);

impl FwRule {
    fn matches(&self, proto: u8, src: Ipv4Address, dport: u16) -> bool {
        if self.proto != 0 && self.proto != proto {
            return false;
        }
        if self.port_lo != 0 || self.port_hi != 0 {
            if proto != Ipv4Header::PROTOCOL_TCP && proto != Ipv4Header::PROTOCOL_UDP {
                return false;
            }
            if dport < self.port_lo || dport > self.port_hi {
                return false;
            }
        }
        let m = if self.src_prefix == 0 { 0 } else { u32::MAX << (32 - self.src_prefix.min(32) as u32) };
        ip_u32(src) & m == ip_u32(self.src) & m
    }
}

/// Evaluate the inbound filter. Returns false if the packet must be dropped.
fn firewall_accept(proto: u8, src: Ipv4Address, dport: u16) -> bool {
    let mut rules = FW_RULES.lock();
    for r in rules.iter_mut() {
        if r.matches(proto, src, dport) {
            r.hits = r.hits.wrapping_add(1);
            if r.drop {
                FW_DROPS.fetch_add(1, core::sync::atomic::Ordering::Relaxed);
                return false;
            }
            return true;
        }
    }
    true
}

/// IPv6 view of the filter: only rules that match any source (prefix 0) apply,
/// since rule sources are IPv4 prefixes. `proto` 1 stands for ICMPv6 echo.
pub(crate) fn firewall_accept6(proto: u8, dport: u16) -> bool {
    let mut rules = FW_RULES.lock();
    for r in rules.iter_mut() {
        if r.src_prefix == 0 && r.matches(proto, Ipv4Address::ZERO, dport) {
            r.hits = r.hits.wrapping_add(1);
            if r.drop {
                FW_DROPS.fetch_add(1, core::sync::atomic::Ordering::Relaxed);
                return false;
            }
            return true;
        }
    }
    true
}

/// Append a rule (or insert at `index` if Some). Errors when the table is full
/// or the rule is malformed.
pub fn fw_add(mut rule: FwRule, index: Option<usize>) -> Result<(), &'static str> {
    if rule.src_prefix > 32 || rule.port_lo > rule.port_hi {
        return Err("invalid rule");
    }
    let m = if rule.src_prefix == 0 { 0 } else { u32::MAX << (32 - rule.src_prefix as u32) };
    rule.src = Ipv4Address((ip_u32(rule.src) & m).to_be_bytes());
    rule.hits = 0;
    let mut rules = FW_RULES.lock();
    if rules.len() >= FW_MAX_RULES {
        return Err("rule table full");
    }
    match index {
        Some(i) if i < rules.len() => rules.insert(i, rule),
        _ => rules.push(rule),
    }
    Ok(())
}

/// Delete the rule at `index`. Returns true if it existed.
pub fn fw_del(index: usize) -> bool {
    let mut rules = FW_RULES.lock();
    if index < rules.len() {
        rules.remove(index);
        true
    } else {
        false
    }
}

/// Remove every rule (back to default-allow).
pub fn fw_flush() {
    FW_RULES.lock().clear();
}

/// Snapshot of the rule list, plus the total packets dropped by the filter.
pub fn fw_list() -> (Vec<FwRule>, u64) {
    (FW_RULES.lock().clone(), FW_DROPS.load(core::sync::atomic::Ordering::Relaxed))
}

// ── Stack-level input stage ───────────────────────────────────────────────────

/// ICMP echo replies sent in the current one-second window (rate limit).
static ICMP_REPLY_WINDOW: Mutex<(u64, u32)> = Mutex::new((0, 0));
const ICMP_REPLIES_PER_SEC: u32 = 100;

pub(crate) fn icmp_reply_allowed() -> bool {
    let now = get_ticks();
    let sec = crate::kernel::interrupts::ms_to_ticks(1000).max(1);
    let mut w = ICMP_REPLY_WINDOW.lock();
    if now.wrapping_sub(w.0) >= sec {
        *w = (now, 0);
    }
    if w.1 >= ICMP_REPLIES_PER_SEC {
        return false;
    }
    w.1 += 1;
    true
}

/// Answer an ICMP echo request addressed to us (the host can now be pinged,
/// and loopback pings get a real reply through the stack).
fn icmp_echo_respond(frame: &[u8], iph: &Ipv4Header, icmp_msg: &[u8]) {
    if icmp_msg.len() < IcmpHeader::HEADER_SIZE || IcmpHeader::calculate_checksum(icmp_msg) != 0 {
        return;
    }
    if !icmp_reply_allowed() {
        return;
    }
    stats::inc(stats::ICMP_OUT_MSGS);
    stats::inc(stats::ICMP_OUT_ECHO_REPS);
    let mut icmp = icmp_msg.to_vec();
    icmp[0] = IcmpHeader::ECHO_REPLY;
    icmp[2] = 0;
    icmp[3] = 0;
    let csum = IcmpHeader::calculate_checksum(&icmp);
    icmp[2] = (csum >> 8) as u8;
    icmp[3] = (csum & 0xff) as u8;
    let mut ip = Ipv4Header::new(iph.dest_ip, iph.src_ip, Ipv4Header::PROTOCOL_ICMP, icmp.len()).to_bytes();
    ip.extend_from_slice(&icmp);
    let dst_mac = MacAddress([frame[6], frame[7], frame[8], frame[9], frame[10], frame[11]]);
    let src_mac = eth0_params().map(|p| p.0).unwrap_or(MacAddress::ZERO);
    if ip.len() > ipv4frag::ETH_MTU && !is_local_addr(iph.src_ip) {
        // A reassembled large echo: answer in fragments.
        ip[6] &= !0x40; // clear DF
        ip[10] = 0;
        ip[11] = 0;
        let c = IcmpHeader::calculate_checksum(&ip[..Ipv4Header::HEADER_SIZE]);
        ip[10] = (c >> 8) as u8;
        ip[11] = c as u8;
        if let Some(frags) = ipv4frag::fragment(&ip, ipv4frag::ETH_MTU) {
            stats::add(stats::IP_FRAG_CREATES, frags.len() as u64);
            stats::inc(stats::IP_FRAG_OKS);
            for f in frags {
                nic_tx(&build_eth_frame(dst_mac, src_mac, EthernetHeader::ETHERTYPE_IPV4, &f));
            }
        }
        return;
    }
    nic_tx(&build_eth_frame(dst_mac, src_mac, EthernetHeader::ETHERTYPE_IPV4, &ip));
}

/// IPv4 input: validation, martian filtering, fragment reassembly, then
/// `ipv4_deliver` (firewall + protocol dispatch).
fn ipv4_input(frame: &[u8], from_lo: bool) {
    let eth = EthernetHeader::HEADER_SIZE;
    stats::inc(stats::IP_IN_RECEIVES);
    let (iph, ihl, ip_len) = match Ipv4Header::parse_validated_any(&frame[eth..]) {
        Some(v) => v,
        None => {
            stats::inc(stats::IP_IN_HDR_ERRORS);
            return;
        }
    };
    if !from_lo && (is_loopback(iph.src_ip) || is_loopback(iph.dest_ip)) {
        return;
    }
    if iph.flags_fragment & 0x3fff != 0 {
        // A fragment: reassemble datagrams for this host (no forwarding).
        if !is_local_addr(iph.dest_ip) && iph.dest_ip != Ipv4Address::BROADCAST {
            return;
        }
        stats::inc(stats::IP_REASM_REQDS);
        let Some(full) = ipv4frag::reassemble(&frame[..eth], &frame[eth..eth + ip_len], ihl) else { return };
        if let Some((h, hl, len)) = Ipv4Header::parse_validated(&full[eth..]) {
            ipv4_deliver(&full, &h, hl, len, from_lo);
        }
        return;
    }
    ipv4_deliver(frame, &iph, ihl, ip_len, from_lo);
}

/// Firewall + dispatch of one complete (unfragmented / reassembled) datagram:
///   * ICMP echo request to us → answered here; destination unreachable /
///     time exceeded → `icmp::handle_error` (and the mailbox); other ICMP →
///     mailbox
///   * TCP to us → `tcp::tcp_input` (connections, listeners, RST for closed ports)
///   * UDP → the bound socket, else the mailbox (DHCP / DNS / NTP probes),
///     answering datagrams to a closed non-ephemeral port with ICMP port
///     unreachable
///   * any other protocol to us → ICMP protocol unreachable
fn ipv4_deliver(frame: &[u8], iph: &Ipv4Header, ihl: usize, ip_len: usize, from_lo: bool) {
    let eth = EthernetHeader::HEADER_SIZE;
    let _ = from_lo;
    let l4 = &frame[eth + ihl..eth + ip_len];
    let dport = match iph.protocol {
        Ipv4Header::PROTOCOL_TCP | Ipv4Header::PROTOCOL_UDP if l4.len() >= 4 => u16::from_be_bytes([l4[2], l4[3]]),
        _ => 0,
    };
    if !firewall_accept(iph.protocol, iph.src_ip, dport) {
        return;
    }
    let local = is_local_addr(iph.dest_ip);
    if local {
        stats::inc(stats::IP_IN_DELIVERS);
    }
    match iph.protocol {
        Ipv4Header::PROTOCOL_ICMP if l4.len() >= IcmpHeader::HEADER_SIZE => {
            stats::inc(stats::ICMP_IN_MSGS);
            if local && l4[0] == IcmpHeader::ECHO_REQUEST && l4[1] == 0 {
                stats::inc(stats::ICMP_IN_ECHOS);
                icmp_echo_respond(frame, iph, l4);
            } else {
                if l4[0] == IcmpHeader::ECHO_REPLY {
                    stats::inc(stats::ICMP_IN_ECHO_REPS);
                }
                if local
                    && matches!(l4[0], icmp::DEST_UNREACH | icmp::TIME_EXCEEDED)
                    && IcmpHeader::calculate_checksum(l4) == 0
                    && l4.len() >= 8 + Ipv4Header::HEADER_SIZE + 8
                {
                    icmp::handle_error(iph.src_ip, l4);
                }
                mailbox_put(frame);
            }
        }
        Ipv4Header::PROTOCOL_TCP if local && l4.len() >= TcpHeader::HEADER_SIZE => {
            if transport_checksum(iph.src_ip, iph.dest_ip, Ipv4Header::PROTOCOL_TCP, l4) != 0 {
                return;
            }
            tcp::tcp_input(IpAddr::V4(iph.src_ip), IpAddr::V4(iph.dest_ip), l4);
        }
        Ipv4Header::PROTOCOL_UDP if l4.len() >= UdpHeader::HEADER_SIZE => {
            let udp = match UdpHeader::from_bytes(l4) {
                Some(u) => u,
                None => return,
            };
            if (udp.length as usize) < UdpHeader::HEADER_SIZE || udp.length as usize > l4.len() || !udp_checksum_ok(iph, l4, &udp) {
                stats::inc(stats::UDP_IN_ERRORS);
                return;
            }
            let payload = &l4[UdpHeader::HEADER_SIZE..udp.length as usize];
            if local && udp_deliver(IpAddr::V4(iph.src_ip), IpAddr::V4(iph.dest_ip), udp.src_port, udp.dest_port, payload) {
                stats::inc(stats::UDP_IN_DATAGRAMS);
                return;
            }
            // No socket. Ports the kernel's own request/response clients use
            // (DHCP 68, ephemeral 49152+ for DNS/NTP probes) go to the mailbox;
            // anything else to a unicast address of ours is a closed port.
            if local && udp.dest_port != DHCP_CLIENT_PORT && udp.dest_port < 49152 {
                stats::inc(stats::UDP_NO_PORTS);
                icmp::send_error(icmp::DEST_UNREACH, icmp::CODE_PORT_UNREACH, &frame[eth..eth + ip_len]);
                return;
            }
            mailbox_put(frame);
        }
        Ipv4Header::PROTOCOL_ICMP | Ipv4Header::PROTOCOL_TCP | Ipv4Header::PROTOCOL_UDP => {}
        _ => {
            if local {
                stats::inc(stats::IP_IN_UNKNOWN_PROTOS);
                icmp::send_error(icmp::DEST_UNREACH, icmp::CODE_PROTO_UNREACH, &frame[eth..eth + ip_len]);
            }
        }
    }
}

/// Per-socket receive queue byte cap for UDP (datagrams can be up to 64 KiB
/// once reassembled; `SOCKET_RX_CAP` bounds the count).
const SOCKET_RX_BYTES: usize = 256 * 1024;

/// Queue a UDP payload on the socket bound to `dport` (same family, matching
/// local address, connected peer if any). Returns false if no socket wants it.
pub(crate) fn udp_deliver(src: IpAddr, dst: IpAddr, sport: u16, dport: u16, payload: &[u8]) -> bool {
    let mut net = NETWORK.lock();
    let mut hit = false;
    for s in net.sockets.iter_mut() {
        if s.socket_type == SocketType::Udp
            && s.local_port == dport
            && s.v6 == dst.is_v6()
            && (s.local.is_unspecified() || s.local == dst)
            && udp_peer_ok(s, src, sport)
        {
            let mut queued: usize = s.rx_buffer.iter().map(|d| d.len()).sum();
            while !s.rx_buffer.is_empty() && (s.rx_buffer.len() >= SOCKET_RX_CAP || queued + payload.len() > SOCKET_RX_BYTES) {
                if let Some(d) = s.rx_buffer.pop_front() {
                    queued -= d.len();
                }
                s.rx_from.pop_front();
                s.stats.drops += 1;
                stats::inc(stats::UDP_RCVBUF_ERRORS);
            }
            s.rx_buffer.push_back(payload.to_vec());
            s.rx_from.push_back((src, sport));
            s.stats.rx_packets += 1;
            s.stats.rx_bytes += payload.len() as u64;
            hit = true;
            break;
        }
    }
    hit
}

/// 18 Hz PIT → milliseconds (coarse; sub-tick replies report as 0).
fn ticks_to_ms(t: u64) -> u32 {
    (t.saturating_mul(1000) / crate::kernel::interrupts::TIMER_FREQ_HZ) as u32
}

/// ARP requests we have outstanding: (target IP, tick sent). Only a reply for one
/// of these may create a cache entry (no unsolicited learning / poisoning).
static ARP_PENDING: Mutex<Vec<(Ipv4Address, u64)>> = Mutex::new(Vec::new());
const ARP_PENDING_CAP: usize = 16;

/// Transmit an ARP request for `target_ip` and remember it as outstanding.
fn arp_send_request(src_mac: MacAddress, src_ip: Ipv4Address, target_ip: Ipv4Address) -> bool {
    {
        let now = get_ticks();
        let ttl = crate::kernel::interrupts::ms_to_ticks(3000);
        let mut p = ARP_PENDING.lock();
        p.retain(|&(ip, t)| ip != target_ip && now.wrapping_sub(t) <= ttl);
        if p.len() >= ARP_PENDING_CAP {
            p.remove(0);
        }
        p.push((target_ip, now));
    }
    nic_tx(&build_arp_request(src_mac, src_ip, target_ip))
}

/// Consume the outstanding request for `ip`, if any (and still fresh).
fn arp_take_pending(ip: Ipv4Address) -> bool {
    let now = get_ticks();
    let ttl = crate::kernel::interrupts::ms_to_ticks(3000);
    let mut p = ARP_PENDING.lock();
    match p.iter().position(|&(i, t)| i == ip && now.wrapping_sub(t) <= ttl) {
        Some(idx) => {
            p.remove(idx);
            true
        }
        None => false,
    }
}

fn build_arp_request(src_mac: MacAddress, src_ip: Ipv4Address, target_ip: Ipv4Address) -> Vec<u8> {
    let mut f = Vec::with_capacity(42);
    f.extend_from_slice(&MacAddress::BROADCAST.0);
    f.extend_from_slice(&src_mac.0);
    f.extend_from_slice(&EthernetHeader::ETHERTYPE_ARP.to_be_bytes());
    f.extend_from_slice(&1u16.to_be_bytes()); // HTYPE: Ethernet
    f.extend_from_slice(&0x0800u16.to_be_bytes()); // PTYPE: IPv4
    f.push(6); // HLEN
    f.push(4); // PLEN
    f.extend_from_slice(&1u16.to_be_bytes()); // OPER: request
    f.extend_from_slice(&src_mac.0);
    f.extend_from_slice(&src_ip.0);
    f.extend_from_slice(&MacAddress::ZERO.0);
    f.extend_from_slice(&target_ip.0);
    f
}

/// Build an ARP reply telling `target` that `src_ip` is at `src_mac`.
fn build_arp_reply(src_mac: MacAddress, src_ip: Ipv4Address, target_mac: MacAddress, target_ip: Ipv4Address) -> Vec<u8> {
    let mut f = Vec::with_capacity(42);
    f.extend_from_slice(&target_mac.0);
    f.extend_from_slice(&src_mac.0);
    f.extend_from_slice(&EthernetHeader::ETHERTYPE_ARP.to_be_bytes());
    f.extend_from_slice(&1u16.to_be_bytes());      // HTYPE: Ethernet
    f.extend_from_slice(&0x0800u16.to_be_bytes()); // PTYPE: IPv4
    f.push(6); // HLEN
    f.push(4); // PLEN
    f.extend_from_slice(&2u16.to_be_bytes());      // OPER: reply
    f.extend_from_slice(&src_mac.0);
    f.extend_from_slice(&src_ip.0);
    f.extend_from_slice(&target_mac.0);
    f.extend_from_slice(&target_ip.0);
    f
}

/// Central ARP handler for every RX poll loop: answer requests addressed to our
/// IP, and learn from replies — but only (a) replies to a request we have
/// outstanding, or (b) refreshes of an existing (non-gateway) entry from a reply
/// addressed to us. Requests and gratuitous/unsolicited replies never create or
/// overwrite entries, so a LAN peer can't poison the cache (esp. the gateway).
/// This is the shared cross-cutting part of the RX demultiplexer — each protocol
/// loop calls it on every frame so ARP keeps working regardless of which socket
/// is polling.
fn arp_handle(frame: &[u8]) {
    if frame.len() < 42 {
        return;
    }
    if u16::from_be_bytes([frame[12], frame[13]]) != EthernetHeader::ETHERTYPE_ARP {
        return;
    }
    // Ethernet/IPv4 ARP only: HTYPE=1, PTYPE=0x0800, HLEN=6, PLEN=4.
    if u16::from_be_bytes([frame[14], frame[15]]) != 1
        || u16::from_be_bytes([frame[16], frame[17]]) != 0x0800
        || frame[18] != 6
        || frame[19] != 4
    {
        return;
    }
    let oper = u16::from_be_bytes([frame[20], frame[21]]);
    let sha = MacAddress([frame[22], frame[23], frame[24], frame[25], frame[26], frame[27]]);
    let spa = Ipv4Address([frame[28], frame[29], frame[30], frame[31]]);
    let tpa = Ipv4Address([frame[38], frame[39], frame[40], frame[41]]);
    let (our_mac, our_ip, _, gateway) = match eth0_params() {
        Some(p) => p,
        None => return,
    };
    if spa == Ipv4Address::ZERO || sha == MacAddress::BROADCAST || sha == MacAddress::ZERO {
        return;
    }
    match oper {
        1 => {
            // Request: reply if it targets our address (don't learn from it).
            if tpa == our_ip {
                let reply = build_arp_reply(our_mac, our_ip, sha, spa);
                nic_tx(&reply);
            }
        }
        2 if tpa == our_ip => {
            let learned = if arp_take_pending(spa) {
                NETWORK.lock().add_arp(spa, sha);
                true
            } else if spa != gateway {
                let mut net = NETWORK.lock();
                if net.arp_cache.iter().any(|e| e.ip == spa) {
                    net.add_arp(spa, sha);
                    true
                } else {
                    false
                }
            } else {
                false
            };
            if learned {
                neigh_resolved(IpAddr::V4(spa), sha);
            }
        }
        _ => {}
    }
}

/// Resolve an IPv4 address to a MAC via a real ARP request/reply exchange.
pub fn arp_resolve(target_ip: Ipv4Address) -> Option<MacAddress> {
    {
        let net = NETWORK.lock();
        if let Some(e) = net.arp_cache.iter().find(|e| e.ip == target_ip) {
            return Some(e.mac);
        }
    }
    if !rtl8139::is_up() {
        return None;
    }
    let (src_mac, src_ip, _, _) = eth0_params()?;

    // Up to 3 attempts, ~700 ms each.
    for _ in 0..3 {
        arp_send_request(src_mac, src_ip, target_ip);
        let start = get_ticks();
        loop {
            net_poll();
            if let Some(mac) = arp_lookup(target_ip) {
                return Some(mac);
            }
            if get_ticks().wrapping_sub(start) > crate::kernel::interrupts::ms_to_ticks(700) {
                break;
            }
            if crate::shell::interrupt_requested() {
                return None;
            }
            core::hint::spin_loop();
        }
    }
    None
}

/// Send one real ICMP echo request and wait for the reply.
/// Returns the round-trip time in milliseconds.
pub fn ping_once(dest_ip: Ipv4Address, seq: u16, timeout_ticks: u64) -> Result<u32, &'static str> {
    // Next hop from the routing table; loopback / our own address is delivered
    // through the local TX→RX path and answered by the kernel's echo responder.
    let route = route_output(dest_ip).ok_or("network unreachable")?;
    if !route.local && !rtl8139::is_up() {
        return Err("NIC not initialised");
    }
    let (src_mac, src_ip) = (route.src_mac, route.src_ip);
    let dst_mac = route_mac_blocking(&route).ok_or("no route to host (ARP failed)")?;

    // Build the ICMP echo request.
    let ident: u16 = 0x4d4f; // "MO"
    let mut icmp = Vec::with_capacity(40);
    icmp.push(IcmpHeader::ECHO_REQUEST);
    icmp.push(0);
    icmp.extend_from_slice(&[0, 0]); // checksum placeholder
    icmp.extend_from_slice(&ident.to_be_bytes());
    icmp.extend_from_slice(&seq.to_be_bytes());
    for i in 0..32u8 {
        icmp.push(i);
    }
    let csum = IcmpHeader::calculate_checksum(&icmp);
    icmp[2] = (csum >> 8) as u8;
    icmp[3] = (csum & 0xff) as u8;

    // Wrap in IPv4 (checksum computed in to_bytes) and Ethernet.
    let iph = Ipv4Header::new(src_ip, dest_ip, Ipv4Header::PROTOCOL_ICMP, icmp.len());
    let mut ip_pkt = iph.to_bytes();
    ip_pkt.extend_from_slice(&icmp);

    let mut frame = Vec::with_capacity(EthernetHeader::HEADER_SIZE + ip_pkt.len());
    frame.extend_from_slice(&dst_mac.0);
    frame.extend_from_slice(&src_mac.0);
    frame.extend_from_slice(&EthernetHeader::ETHERTYPE_IPV4.to_be_bytes());
    frame.extend_from_slice(&ip_pkt);

    let start = get_ticks();
    if !nic_tx(&frame) {
        return Err("transmit failed");
    }

    loop {
        if let Some(rx) = poll_take(|f| match_echo_reply(f, IpAddr::V4(dest_ip), ident, seq, start).is_some()) {
            return Ok(match_echo_reply(&rx, IpAddr::V4(dest_ip), ident, seq, start).unwrap_or(0));
        }
        if get_ticks().wrapping_sub(start) > timeout_ticks {
            return Err("request timed out");
        }
        if crate::shell::interrupt_requested() {
            return Err("interrupted");
        }
        core::hint::spin_loop();
    }
}

// ── Non-blocking ICMP / ICMPv6 ping (restartable-syscall friendly) ───────────
//
// `ping_step_any` never spins: the first call for a (pid, seq) sends the echo
// (parked in the neighbor-wait queue until ARP/ND resolves the next hop), later
// calls poll the stack once and look for the reply in the mailbox. The
// restartable-syscall path re-invokes it until it returns a terminal state.

/// Result of one non-blocking ping step.
pub enum PingStep {
    Done(u32), // round-trip time in ms (0 = sub-tick)
    TimedOut,
    Pending,
    Error,
}

struct PingProbe {
    pid: u64,
    seq: u16,
    dest: IpAddr,
    ident: u16,
    start: u64,
}

static PING_TABLE: Mutex<Vec<PingProbe>> = Mutex::new(Vec::new());
const PING_IDENT: u16 = 0x4d4f; // "MO"

/// Non-blocking ARP cache lookup (no wire round-trip).
fn arp_lookup(ip: Ipv4Address) -> Option<MacAddress> {
    NETWORK.lock().arp_cache.iter().find(|e| e.ip == ip).map(|e| e.mac)
}

/// Fire off one ARP request (non-blocking, at most once a second per target).
fn arp_kick(target: Ipv4Address) {
    {
        let now = get_ticks();
        let sec = crate::kernel::interrupts::ms_to_ticks(1000);
        if ARP_PENDING.lock().iter().any(|&(ip, t)| ip == target && now.wrapping_sub(t) < sec) {
            return;
        }
    }
    if let Some((src_mac, src_ip, _, _)) = eth0_params() {
        if rtl8139::is_up() {
            arp_send_request(src_mac, src_ip, target);
        }
    }
}

/// ICMP (v4) or ICMPv6 echo request message with its checksum.
fn build_echo(src: IpAddr, dst: IpAddr, ident: u16, seq: u16) -> Vec<u8> {
    let mut m = Vec::with_capacity(40);
    m.push(if dst.is_v6() { 128 } else { IcmpHeader::ECHO_REQUEST });
    m.push(0);
    m.extend_from_slice(&[0, 0]);
    m.extend_from_slice(&ident.to_be_bytes());
    m.extend_from_slice(&seq.to_be_bytes());
    for i in 0..32u8 {
        m.push(i);
    }
    let c = if dst.is_v6() { l4_checksum(src, dst, 58, &m) } else { IcmpHeader::calculate_checksum(&m) };
    m[2] = (c >> 8) as u8;
    m[3] = c as u8;
    m
}

/// Send one echo request to `dst` from the selected source address.
fn send_echo_any(dst: IpAddr, ident: u16, seq: u16) -> bool {
    let Some(src) = select_src(dst) else { return false };
    let msg = build_echo(src, dst, ident, seq);
    let proto = if dst.is_v6() { 58 } else { Ipv4Header::PROTOCOL_ICMP };
    matches!(ip_send(src, dst, proto, &msg), TxResult::Sent | TxResult::Pending)
}

/// Is `rx` the echo reply we're waiting for? Returns the RTT in ms if so.
fn match_echo_reply(rx: &[u8], dest: IpAddr, ident: u16, seq: u16, start: u64) -> Option<u32> {
    let eth = EthernetHeader::HEADER_SIZE;
    if rx.len() < eth + 8 {
        return None;
    }
    let et = u16::from_be_bytes([rx[12], rx[13]]);
    let msg: &[u8] = match dest {
        IpAddr::V4(d) => {
            if et != EthernetHeader::ETHERTYPE_IPV4 {
                return None;
            }
            let (iph, ihl, len) = Ipv4Header::parse_validated(&rx[eth..])?;
            if iph.protocol != Ipv4Header::PROTOCOL_ICMP || iph.src_ip != d {
                return None;
            }
            let m = &rx[eth + ihl..eth + len];
            if m.len() < 8 || m[0] != IcmpHeader::ECHO_REPLY {
                return None;
            }
            m
        }
        IpAddr::V6(d) => {
            if et != EthernetHeader::ETHERTYPE_IPV6 || rx.len() < eth + 48 || rx[eth + 6] != 58 {
                return None;
            }
            if rx[eth + 8..eth + 24] != d.0 {
                return None;
            }
            let m = &rx[eth + 40..];
            if m[0] != 129 {
                return None;
            }
            m
        }
    };
    if u16::from_be_bytes([msg[4], msg[5]]) == ident && u16::from_be_bytes([msg[6], msg[7]]) == seq {
        Some(ticks_to_ms(get_ticks().wrapping_sub(start)))
    } else {
        None
    }
}

/// IPv4 ping step (kept for the `net_ping` syscall).
pub fn ping_step(pid: u64, dest_ip: Ipv4Address, seq: u16, timeout_ticks: u64) -> PingStep {
    ping_step_any(pid, IpAddr::V4(dest_ip), seq, timeout_ticks)
}

/// One non-blocking ping step (IPv4 or IPv6) for process `pid`.
pub fn ping_step_any(pid: u64, dest: IpAddr, seq: u16, timeout_ticks: u64) -> PingStep {
    let now = get_ticks();
    let current = PING_TABLE
        .lock()
        .iter()
        .find(|p| p.pid == pid)
        .map(|p| (p.seq == seq && p.dest == dest, p.ident, p.start))
        .filter(|c| c.0);
    let Some((_, ident, start)) = current else {
        PING_TABLE.lock().retain(|p| p.pid != pid);
        if !send_echo_any(dest, PING_IDENT, seq) {
            return PingStep::Error;
        }
        PING_TABLE.lock().push(PingProbe { pid, seq, dest, ident: PING_IDENT, start: now });
        return PingStep::Pending;
    };
    if let Some(rx) = poll_take(|f| match_echo_reply(f, dest, ident, seq, start).is_some()) {
        PING_TABLE.lock().retain(|p| p.pid != pid);
        return PingStep::Done(match_echo_reply(&rx, dest, ident, seq, start).unwrap_or(0));
    }
    if now.wrapping_sub(start) > timeout_ticks {
        PING_TABLE.lock().retain(|p| p.pid != pid);
        return PingStep::TimedOut;
    }
    PingStep::Pending
}

// ── DHCP client (BOOTP / RFC 2131) ────────────────────────────────────────────
//
// A minimal DORA client: DISCOVER → OFFER → REQUEST → ACK. Runs at boot over the
// raw NIC with L2/L3 broadcast (no ARP, no IP yet), then applies the lease to
// eth0. On any failure the caller keeps the static fallback address.

const DHCP_CLIENT_PORT: u16 = 68;
const DHCP_SERVER_PORT: u16 = 67;
const DHCP_MAGIC: u32 = 0x6382_5363;
const DHCP_DISCOVER: u8 = 1;
const DHCP_OFFER: u8 = 2;
const DHCP_REQUEST: u8 = 3;
const DHCP_ACK: u8 = 5;

/// A parsed DHCP lease (only the fields we apply).
#[derive(Debug, Clone, Copy)]
pub struct DhcpLease {
    pub yiaddr: Ipv4Address,
    pub netmask: Ipv4Address,
    pub gateway: Ipv4Address,
    pub dns: Ipv4Address,
    pub server_id: Ipv4Address,
    pub lease_secs: u32,
}

/// Build a full Ethernet/IPv4/UDP/BOOTP DHCP frame (broadcast).
fn build_dhcp_frame(
    msg_type: u8,
    xid: u32,
    mac: MacAddress,
    requested_ip: Option<Ipv4Address>,
    server_id: Option<Ipv4Address>,
) -> Vec<u8> {
    let mut b = Vec::with_capacity(300);
    b.push(1); // op = BOOTREQUEST
    b.push(1); // htype = Ethernet
    b.push(6); // hlen
    b.push(0); // hops
    b.extend_from_slice(&xid.to_be_bytes());
    b.extend_from_slice(&0u16.to_be_bytes()); // secs
    b.extend_from_slice(&0x8000u16.to_be_bytes()); // flags: broadcast
    b.extend_from_slice(&Ipv4Address::ZERO.0); // ciaddr
    b.extend_from_slice(&Ipv4Address::ZERO.0); // yiaddr
    b.extend_from_slice(&Ipv4Address::ZERO.0); // siaddr
    b.extend_from_slice(&Ipv4Address::ZERO.0); // giaddr
    b.extend_from_slice(&mac.0); // chaddr (6) ...
    b.extend_from_slice(&[0u8; 10]); // ... + 10 pad = 16
    b.extend_from_slice(&[0u8; 64]); // sname
    b.extend_from_slice(&[0u8; 128]); // file
    b.extend_from_slice(&DHCP_MAGIC.to_be_bytes()); // magic cookie
    // Options.
    b.push(53); b.push(1); b.push(msg_type); // DHCP message type
    if let Some(ip) = requested_ip {
        b.push(50); b.push(4); b.extend_from_slice(&ip.0); // requested IP
    }
    if let Some(sid) = server_id {
        b.push(54); b.push(4); b.extend_from_slice(&sid.0); // server identifier
    }
    b.push(55); b.push(4); b.extend_from_slice(&[1, 3, 6, 51]); // param request list
    b.push(255); // end
    while b.len() < 300 { b.push(0); } // pad to BOOTP minimum

    let pkt = build_udp_packet(
        Ipv4Address::ZERO,
        Ipv4Address::BROADCAST,
        DHCP_CLIENT_PORT,
        DHCP_SERVER_PORT,
        &b,
    );
    build_eth_frame(MacAddress::BROADCAST, mac, EthernetHeader::ETHERTYPE_IPV4, &pkt)
}

/// Parse a received Ethernet frame as a DHCP reply for our transaction.
/// Returns (message type, lease).
fn parse_dhcp(frame: &[u8], xid: u32, our_mac: MacAddress) -> Option<(u8, DhcpLease)> {
    let eth = EthernetHeader::HEADER_SIZE;
    if frame.len() < eth + Ipv4Header::HEADER_SIZE + UdpHeader::HEADER_SIZE + 240 {
        return None;
    }
    if u16::from_be_bytes([frame[12], frame[13]]) != EthernetHeader::ETHERTYPE_IPV4 {
        return None;
    }
    let (iph, ihl, ip_len) = Ipv4Header::parse_validated(&frame[eth..])?;
    if iph.protocol != Ipv4Header::PROTOCOL_UDP {
        return None;
    }
    let uoff = eth + ihl;
    let udp = UdpHeader::from_bytes(&frame[uoff..])?;
    if udp.dest_port != DHCP_CLIENT_PORT || udp.src_port != DHCP_SERVER_PORT {
        return None;
    }
    if !udp_checksum_ok(&iph, &frame[uoff..eth + ip_len], &udp) {
        return None;
    }
    let boot = uoff + UdpHeader::HEADER_SIZE;
    if frame.len() < boot + 240 {
        return None;
    }
    // op must be BOOTREPLY (2); xid must match; chaddr must be our MAC.
    if frame[boot] != 2 {
        return None;
    }
    if u32::from_be_bytes([frame[boot + 4], frame[boot + 5], frame[boot + 6], frame[boot + 7]]) != xid {
        return None;
    }
    if frame[boot + 28..boot + 34] != our_mac.0 {
        return None;
    }
    let yiaddr = Ipv4Address([frame[boot + 16], frame[boot + 17], frame[boot + 18], frame[boot + 19]]);
    // Magic cookie then options at boot+236.
    if u32::from_be_bytes([frame[boot + 236], frame[boot + 237], frame[boot + 238], frame[boot + 239]]) != DHCP_MAGIC {
        return None;
    }
    let mut msg_type = 0u8;
    let mut netmask = Ipv4Address([255, 255, 255, 0]);
    let mut gateway = Ipv4Address::ZERO;
    let mut dns = Ipv4Address::ZERO;
    let mut server_id = Ipv4Address::ZERO;
    let mut lease_secs = 0u32;
    let mut p = boot + 240;
    while p < frame.len() {
        let code = frame[p];
        if code == 255 { break; }      // end
        if code == 0 { p += 1; continue; } // pad
        if p + 1 >= frame.len() { break; }
        let len = frame[p + 1] as usize;
        let data_start = p + 2;
        if data_start + len > frame.len() { break; }
        let data = &frame[data_start..data_start + len];
        match code {
            53 if len >= 1 => msg_type = data[0],
            1  if len >= 4 => netmask = Ipv4Address([data[0], data[1], data[2], data[3]]),
            3  if len >= 4 => gateway = Ipv4Address([data[0], data[1], data[2], data[3]]),
            6  if len >= 4 => dns = Ipv4Address([data[0], data[1], data[2], data[3]]),
            54 if len >= 4 => server_id = Ipv4Address([data[0], data[1], data[2], data[3]]),
            51 if len >= 4 => lease_secs = u32::from_be_bytes([data[0], data[1], data[2], data[3]]),
            _ => {}
        }
        p = data_start + len;
    }
    if msg_type == 0 {
        return None;
    }
    Some((msg_type, DhcpLease { yiaddr, netmask, gateway, dns, server_id, lease_secs }))
}

/// Broadcast `frame`, then poll the RX ring for a DHCP reply of `want_type`.
fn dhcp_txrx(frame: &[u8], xid: u32, our_mac: MacAddress, want_type: u8, timeout_ticks: u64) -> Option<DhcpLease> {
    if !nic_tx(frame) {
        return None;
    }
    let start = get_ticks();
    loop {
        if let Some(rx) = poll_take(|f| matches!(parse_dhcp(f, xid, our_mac), Some((mt, _)) if mt == want_type)) {
            if let Some((_, lease)) = parse_dhcp(&rx, xid, our_mac) {
                return Some(lease);
            }
        }
        if get_ticks().wrapping_sub(start) > timeout_ticks {
            return None;
        }
        core::hint::spin_loop();
    }
}

/// Run the DHCP DORA exchange and apply the lease to eth0. Returns true on a
/// successful lease. Must be called with interrupts enabled (it relies on the
/// PIT for its timeouts). Keeps the pre-configured static address on failure.
pub fn dhcp_configure() -> bool {
    if !rtl8139::is_up() {
        return false;
    }
    let our_mac = match eth0_params() {
        Some((mac, _, _, _)) => mac,
        None => return false,
    };
    let xid: u32 = net_random64() as u32;

    // DISCOVER → OFFER (a few attempts; UDP is lossy).
    let offer = {
        let mut found = None;
        for _ in 0..3 {
            let disc = build_dhcp_frame(DHCP_DISCOVER, xid, our_mac, None, None);
            if let Some(o) = dhcp_txrx(&disc, xid, our_mac, DHCP_OFFER, crate::kernel::interrupts::ms_to_ticks(1000)) {
                found = Some(o);
                break;
            }
        }
        match found {
            Some(o) => o,
            None => return false,
        }
    };

    // REQUEST → ACK.
    let ack = {
        let mut found = None;
        for _ in 0..3 {
            let req = build_dhcp_frame(
                DHCP_REQUEST,
                xid,
                our_mac,
                Some(offer.yiaddr),
                Some(offer.server_id),
            );
            if let Some(a) = dhcp_txrx(&req, xid, our_mac, DHCP_ACK, crate::kernel::interrupts::ms_to_ticks(1000)) {
                found = Some(a);
                break;
            }
        }
        match found {
            Some(a) => a,
            None => return false,
        }
    };

    // Apply the lease.
    {
        let mut net = NETWORK.lock();
        let mut old = None;
        if let Some(iface) = net.get_interface_mut("eth0") {
            old = Some((iface.ip, iface.netmask));
            iface.ip = ack.yiaddr;
            iface.netmask = ack.netmask;
            if ack.gateway != Ipv4Address::ZERO {
                iface.gateway = ack.gateway;
            }
        }
        if ack.dns != Ipv4Address::ZERO {
            net.dns_server = ack.dns;
        }
        net.dhcp_managed = true;
        // Re-point the connected-subnet route and the default route at the lease
        // (user-added static routes are left alone).
        if let Some((old_ip, old_mask)) = old {
            let gw = net.get_interface("eth0").map(|i| i.gateway).unwrap_or(Ipv4Address::ZERO);
            refresh_eth0_routes(&mut net, old_ip, old_mask, ack.yiaddr, ack.netmask, gw);
        }
    }
    crate::serial_println!(
        "[dhcp] lease IP={} mask={} gw={} dns={} lease={}s",
        ack.yiaddr.to_string(),
        ack.netmask.to_string(),
        ack.gateway.to_string(),
        ack.dns.to_string(),
        ack.lease_secs
    );
    // First lease of this boot: set the wall clock via SNTP (once).
    ntp_boot_sync();
    // Opt-in boot self-test (build with MIKRO_NET_SELFTEST=1).
    selftest::run();
    true
}

// ── SNTP client (RFC 4330) ────────────────────────────────────────────────────
//
// One client-mode request over UDP/123; the reply must come from the server's
// port 123, be server mode (4) with a sane stratum, and echo our random transmit
// timestamp in its originate field (so an off-path attacker can't inject a
// time). The wall clock is set through the RTC's software offset
// (`rtc::set_unix_secs`), which also re-anchors the vDSO clock.

/// Default NTP server (resolved via DNS; under QEMU user networking outbound
/// UDP/123 is NATed to the host's network).
pub const NTP_DEFAULT_SERVER: &str = "pool.ntp.org";
const NTP_PORT: u16 = 123;
/// Seconds between the NTP era-0 epoch (1900) and the Unix epoch (1970).
const NTP_UNIX_DELTA: u64 = 2_208_988_800;
/// Refuse answers before 2024-01-01 — a broken or hostile server must not be
/// able to roll the clock back to 1900/1970.
const NTP_MIN_SANE_UNIX: u64 = 1_704_067_200;

static NTP_BOOT_DONE: core::sync::atomic::AtomicBool = core::sync::atomic::AtomicBool::new(false);

/// Result of the last successful sync: (unix secs set, applied offset, server).
static NTP_LAST: Mutex<Option<(u64, i64, Ipv4Address)>> = Mutex::new(None);

fn ntp_reply_ok(d: &[u8], nonce: u64) -> bool {
    if d.len() < 48 {
        return false;
    }
    let li = d[0] >> 6;
    let mode = d[0] & 7;
    let stratum = d[1];
    li != 3
        && mode == 4
        && (1..16).contains(&stratum)
        && d[24..32] == nonce.to_be_bytes()
        && d[40..48] != [0u8; 8]
}

/// Ask `server` (hostname or dotted quad) for the time. Returns Unix seconds
/// (rounded, corrected by half the round-trip time). Blocking (bounded); run
/// with interrupts enabled (`with_blocking_net`).
pub fn ntp_query(server: &str) -> Result<(u64, Ipv4Address), &'static str> {
    let ip = resolve_host(server).ok_or("cannot resolve NTP server")?;
    let port = NETWORK.lock().alloc_ephemeral_port();
    for _ in 0..3 {
        let nonce = net_random64();
        let mut pkt = [0u8; 48];
        pkt[0] = 0x23; // LI=0, VN=4, Mode=3 (client)
        pkt[40..48].copy_from_slice(&nonce.to_be_bytes()); // transmit ts = nonce
        let start = get_ticks();
        match udp_request(ip, NTP_PORT, port, &pkt, crate::kernel::interrupts::ms_to_ticks(1500), |sip, sport, d| {
            sip == ip && sport == NTP_PORT && ntp_reply_ok(d, nonce)
        }) {
            Ok((_, _, d)) => {
                let rtt_ms = ticks_to_ms(get_ticks().wrapping_sub(start)) as u64;
                let secs = u32::from_be_bytes([d[40], d[41], d[42], d[43]]) as u64;
                let frac = u32::from_be_bytes([d[44], d[45], d[46], d[47]]) as u64;
                // Era 0 ends in 2036; values below the Unix delta are era 1.
                let ntp_secs = if secs < NTP_UNIX_DELTA { secs + (1u64 << 32) } else { secs };
                let ms = ((frac * 1000) >> 32) + rtt_ms / 2 + 500; // +500: round
                let unix = ntp_secs - NTP_UNIX_DELTA + ms / 1000;
                if unix < NTP_MIN_SANE_UNIX {
                    return Err("NTP server returned an implausible time");
                }
                return Ok((unix, ip));
            }
            Err("interrupted") => return Err("interrupted"),
            Err("request timed out") => continue,
            Err(e) => return Err(e),
        }
    }
    Err("NTP request timed out")
}

/// Query `server` and set the wall clock. Returns (new unix secs, offset applied).
pub fn ntp_sync(server: &str) -> Result<(u64, i64), &'static str> {
    let (unix, ip) = ntp_query(server)?;
    let before = crate::drivers::rtc::unix_secs();
    crate::drivers::rtc::set_unix_secs(unix);
    let offset = unix as i64 - before as i64;
    *NTP_LAST.lock() = Some((unix, offset, ip));
    crate::serial_println!("[ntp] clock set from {} ({}): unix={} offset={:+}s", server, ip.to_string(), unix, offset);
    Ok((unix, offset))
}

/// The last successful sync, if any: (unix secs set, offset, server address).
pub fn ntp_last() -> Option<(u64, i64, Ipv4Address)> {
    *NTP_LAST.lock()
}

/// One-shot boot synchronisation, run after the first successful DHCP lease.
fn ntp_boot_sync() {
    if NTP_BOOT_DONE.swap(true, core::sync::atomic::Ordering::SeqCst) {
        return;
    }
    if let Err(e) = ntp_sync(NTP_DEFAULT_SERVER) {
        crate::serial_println!("[ntp] boot sync with {} failed: {}", NTP_DEFAULT_SERVER, e);
    }
}

// ── DNS-over-UDP client ───────────────────────────────────────────────────────
//
// A minimal RFC 1035 stub resolver for A and AAAA records: builds a query, sends
// it to the configured recursive resolver over UDP/53, and takes the first
// record of the asked type from the answer section (CNAME chains in the same
// answer are skipped over, name compression handled). NXDOMAIN / NODATA fail
// fast; AAAA misses are negatively cached so "AAAA, then fall back to A" is
// cheap on the restartable-syscall path.

const DNS_PORT: u16 = 53;
pub const QTYPE_A: u16 = 1;
pub const QTYPE_AAAA: u16 = 28;
/// Negative-cache lifetime for AAAA misses.
const DNS_NEG_TTL_SECS: u32 = 30;

/// Encode `hostname` as a wire QNAME: length-prefixed labels, zero-terminated.
fn dns_encode_qname(hostname: &str) -> Vec<u8> {
    let mut q = Vec::with_capacity(hostname.len() + 2);
    for label in hostname.split('.') {
        if label.is_empty() {
            continue;
        }
        let bytes = label.as_bytes();
        let len = bytes.len().min(63);
        q.push(len as u8);
        q.extend_from_slice(&bytes[..len]);
    }
    q.push(0); // root label
    q
}

fn build_dns_query(xid: u16, hostname: &str, qtype: u16) -> Vec<u8> {
    let mut q = Vec::with_capacity(18 + hostname.len());
    q.extend_from_slice(&xid.to_be_bytes());
    q.extend_from_slice(&0x0100u16.to_be_bytes()); // flags: standard query, recursion desired
    q.extend_from_slice(&1u16.to_be_bytes()); // QDCOUNT = 1
    q.extend_from_slice(&0u16.to_be_bytes()); // ANCOUNT
    q.extend_from_slice(&0u16.to_be_bytes()); // NSCOUNT
    q.extend_from_slice(&0u16.to_be_bytes()); // ARCOUNT
    q.extend_from_slice(&dns_encode_qname(hostname));
    q.extend_from_slice(&qtype.to_be_bytes());
    q.extend_from_slice(&1u16.to_be_bytes()); // QCLASS = IN
    q
}

/// Skip a (possibly compression-using) DNS name starting at `pos`; returns the
/// offset just past the name in the wire stream (not following the pointer).
fn dns_skip_name(msg: &[u8], mut pos: usize) -> Option<usize> {
    loop {
        let len = *msg.get(pos)?;
        if len & 0xc0 == 0xc0 {
            // Compression pointer occupies two bytes; the name ends here. Confirm the
            // second pointer byte is actually present before returning past it, so a
            // truncated pointer can't hand a caller an out-of-bounds resume offset.
            msg.get(pos + 1)?;
            return Some(pos + 2);
        }
        if len == 0 {
            return Some(pos + 1);
        }
        pos += 1 + len as usize;
        if pos > msg.len() {
            return None;
        }
    }
}

/// A resolver reply to one of our queries.
enum DnsReply {
    /// First record of the asked type: (RDATA, TTL).
    Answer(Vec<u8>, u32),
    /// NXDOMAIN / error RCODE / no record of that type.
    NoData,
}

/// Parse a DNS reply to our `qtype` query for `hostname` (transaction `xid`).
/// The reply must echo exactly our question (name compared case-insensitively,
/// QTYPE, QCLASS=IN) so an answer to some other query can't be cached under our
/// name. None = not a reply to this query.
fn parse_dns_response(xid: u16, hostname: &str, qtype: u16, resp: &[u8]) -> Option<DnsReply> {
    if resp.len() < 12 || u16::from_be_bytes([resp[0], resp[1]]) != xid {
        return None;
    }
    let flags = u16::from_be_bytes([resp[2], resp[3]]);
    if flags & 0x8000 == 0 {
        return None; // not a response
    }
    let qd = u16::from_be_bytes([resp[4], resp[5]]) as usize;
    let an = u16::from_be_bytes([resp[6], resp[7]]) as usize;
    if qd != 1 {
        return None;
    }
    let qname = dns_encode_qname(hostname);
    let qend = 12 + qname.len();
    if resp.len() < qend + 4 || !resp[12..qend].eq_ignore_ascii_case(&qname) {
        return None;
    }
    let qt = qtype.to_be_bytes();
    if resp[qend..qend + 4] != [qt[0], qt[1], 0, 1] {
        return None;
    }
    if flags & 0x000f != 0 {
        return Some(DnsReply::NoData); // NXDOMAIN, SERVFAIL, REFUSED ...
    }
    let want_len = if qtype == QTYPE_AAAA { 16 } else { 4 };
    let mut pos = qend + 4;
    for _ in 0..an {
        pos = dns_skip_name(resp, pos)?;
        if pos + 10 > resp.len() {
            return None;
        }
        let rtype = u16::from_be_bytes([resp[pos], resp[pos + 1]]);
        let rclass = u16::from_be_bytes([resp[pos + 2], resp[pos + 3]]);
        let ttl = u32::from_be_bytes([resp[pos + 4], resp[pos + 5], resp[pos + 6], resp[pos + 7]]);
        let rdlen = u16::from_be_bytes([resp[pos + 8], resp[pos + 9]]) as usize;
        pos += 10;
        if pos + rdlen > resp.len() {
            return None;
        }
        if rtype == qtype && rclass == 1 && rdlen == want_len {
            return Some(DnsReply::Answer(resp[pos..pos + rdlen].to_vec(), ttl));
        }
        pos += rdlen;
    }
    Some(DnsReply::NoData)
}

/// Resolve a hostname to an IPv4 address via a real DNS query over the wire
/// (blocking; kernel-context callers). On success the answer is cached.
pub fn dns_query(hostname: &str) -> Option<Ipv4Address> {
    let (server, src_port, xid) = {
        let mut net = NETWORK.lock();
        let server = net.dns_server;
        let port = net.alloc_ephemeral_port();
        (server, port, net_random64() as u16)
    };
    let query = build_dns_query(xid, hostname, QTYPE_A);
    for _ in 0..2 {
        // Accept only the configured resolver's port-53 reply to this exact query.
        match udp_request(server, DNS_PORT, src_port, &query, crate::kernel::interrupts::ms_to_ticks(700), |sip, sport, resp| {
            sip == server && sport == DNS_PORT && parse_dns_response(xid, hostname, QTYPE_A, resp).is_some()
        }) {
            Ok((_, _, resp)) => match parse_dns_response(xid, hostname, QTYPE_A, &resp) {
                Some(DnsReply::Answer(r, ttl)) => {
                    let ip = Ipv4Address([r[0], r[1], r[2], r[3]]);
                    NETWORK.lock().dns_add_ttl(hostname, ip, ttl);
                    return Some(ip);
                }
                _ => return None,
            },
            Err("interrupted") => return None,
            Err(_) => continue,
        }
    }
    None
}

// ── Non-blocking DNS (restartable-syscall friendly) ───────────────────────────

/// Result of one non-blocking A-record DNS step.
pub enum DnsStep {
    Done(Ipv4Address),
    Pending,
    Failed,
}

/// Result of one non-blocking DNS step for any record type.
pub enum DnsStepAny {
    Done(IpAddr),
    Pending,
    Failed,
}

struct DnsProbe {
    pid: u64,
    name: String,
    qtype: u16,
    xid: u16,
    server: Ipv4Address,
    src_port: u16,
    start: u64,
    /// Tick of the last transmission, and how many re-sends were made — a
    /// lost query or reply (UDP) otherwise fails the whole lookup.
    last_tx: u64,
    resends: u8,
}

/// Re-send an unanswered query after this many ms, at most `DNS_MAX_RESENDS` times.
const DNS_RESEND_MS: u64 = 400;
const DNS_MAX_RESENDS: u8 = 2;

static DNS_TABLE: Mutex<Vec<DnsProbe>> = Mutex::new(Vec::new());

fn send_dns_query(server: Ipv4Address, src_port: u16, xid: u16, name: &str, qtype: u16) -> bool {
    let query = build_dns_query(xid, name, qtype);
    udp_send_to(IpAddr::V4(server), DNS_PORT, src_port, &query).is_ok()
}

/// A-record step (the `net_resolve` syscall).
pub fn dns_step(pid: u64, name: &str, timeout_ticks: u64) -> DnsStep {
    match dns_step_q(pid, name, QTYPE_A, timeout_ticks) {
        DnsStepAny::Done(IpAddr::V4(ip)) => DnsStep::Done(ip),
        DnsStepAny::Done(_) | DnsStepAny::Failed => DnsStep::Failed,
        DnsStepAny::Pending => DnsStep::Pending,
    }
}

/// Cached answer for (name, qtype): Some(Some(ip)) hit, Some(None) negative.
fn dns_cached(name: &str, qtype: u16) -> Option<Option<IpAddr>> {
    let net = NETWORK.lock();
    if qtype == QTYPE_A {
        return net.dns_lookup(name).map(|ip| Some(IpAddr::V4(ip)));
    }
    if name == "localhost" {
        return Some(Some(IpAddr::V6(Ipv6Address::LOOPBACK)));
    }
    let now = get_ticks();
    net.dns6_cache
        .iter()
        .find(|e| e.0 == name && now.wrapping_sub(e.2) >= (1 << 62))
        .map(|e| e.1.map(IpAddr::V6))
}

fn dns6_store(name: &str, ip: Option<Ipv6Address>, ttl: u32) {
    let ttl = ttl.min(DNS_MAX_TTL_SECS).max(1);
    let exp = get_ticks().wrapping_add(crate::kernel::interrupts::ms_to_ticks(ttl as u64 * 1000)).max(1);
    let mut net = NETWORK.lock();
    let now = get_ticks();
    net.dns6_cache.retain(|e| e.0 != name && now.wrapping_sub(e.2) >= (1 << 62));
    if net.dns6_cache.len() >= DNS_CACHE_CAP {
        net.dns6_cache.remove(0);
    }
    net.dns6_cache.push((String::from(name), ip, exp));
}

/// The UDP datagram carried by a parked frame: (src, sport, dport, payload).
/// (Frames reach the mailbox only after IP + UDP checksum validation.)
fn udp_of_frame(f: &[u8]) -> Option<(IpAddr, u16, u16, &[u8])> {
    let eth = EthernetHeader::HEADER_SIZE;
    if f.len() < eth + 28 {
        return None;
    }
    let (src, l4) = match u16::from_be_bytes([f[12], f[13]]) {
        EthernetHeader::ETHERTYPE_IPV4 => {
            let (iph, ihl, len) = Ipv4Header::parse_validated(&f[eth..])?;
            if iph.protocol != Ipv4Header::PROTOCOL_UDP {
                return None;
            }
            (IpAddr::V4(iph.src_ip), &f[eth + ihl..eth + len])
        }
        EthernetHeader::ETHERTYPE_IPV6 => {
            if f.len() < eth + 48 || f[eth + 6] != 17 {
                return None;
            }
            let mut a = [0u8; 16];
            a.copy_from_slice(&f[eth + 8..eth + 24]);
            let end = (eth + 40 + u16::from_be_bytes([f[eth + 4], f[eth + 5]]) as usize).min(f.len());
            (IpAddr::V6(Ipv6Address(a)), &f[eth + 40..end])
        }
        _ => return None,
    };
    if l4.len() < 8 {
        return None;
    }
    let ulen = (u16::from_be_bytes([l4[4], l4[5]]) as usize).clamp(8, l4.len());
    Some((src, u16::from_be_bytes([l4[0], l4[1]]), u16::from_be_bytes([l4[2], l4[3]]), &l4[8..ulen]))
}

/// One non-blocking DNS resolution step for `pid` and record type `qtype`
/// (A or AAAA). Literal/cache hits resolve instantly; otherwise the query is
/// sent once (re-sent on loss) and each call polls the stack for the reply.
pub fn dns_step_q(pid: u64, name: &str, qtype: u16, timeout_ticks: u64) -> DnsStepAny {
    if qtype == QTYPE_A {
        if let Some(ip) = Ipv4Address::from_str(name) {
            return DnsStepAny::Done(IpAddr::V4(ip));
        }
    } else if let Some(ip) = Ipv6Address::from_str(name) {
        return DnsStepAny::Done(IpAddr::V6(ip));
    }
    match dns_cached(name, qtype) {
        Some(Some(ip)) => return DnsStepAny::Done(ip),
        Some(None) => return DnsStepAny::Failed,
        None => {}
    }
    let now = get_ticks();
    let probe = DNS_TABLE
        .lock()
        .iter()
        .find(|p| p.pid == pid && p.name == name && p.qtype == qtype)
        .map(|p| (p.xid, p.server, p.src_port, p.start, p.last_tx, p.resends));
    let Some((xid, server, src_port, start, last_tx, resends)) = probe else {
        DNS_TABLE.lock().retain(|p| p.pid != pid);
        let (server, src_port, xid) = {
            let mut net = NETWORK.lock();
            let server = net.dns_server;
            let port = net.alloc_ephemeral_port();
            (server, port, net_random64() as u16)
        };
        if !send_dns_query(server, src_port, xid, name, qtype) {
            return DnsStepAny::Failed;
        }
        DNS_TABLE.lock().push(DnsProbe {
            pid,
            name: String::from(name),
            qtype,
            xid,
            server,
            src_port,
            start: now,
            last_tx: now,
            resends: 0,
        });
        return DnsStepAny::Pending;
    };
    let matches = |f: &[u8]| -> bool {
        match udp_of_frame(f) {
            Some((sip, sport, dport, data)) => {
                sip == IpAddr::V4(server)
                    && sport == DNS_PORT
                    && dport == src_port
                    && parse_dns_response(xid, name, qtype, data).is_some()
            }
            None => false,
        }
    };
    if let Some(f) = poll_take(matches) {
        DNS_TABLE.lock().retain(|p| p.pid != pid);
        let reply = udp_of_frame(&f).and_then(|(_, _, _, d)| parse_dns_response(xid, name, qtype, d));
        return match reply {
            Some(DnsReply::Answer(r, ttl)) if qtype == QTYPE_A => {
                let ip = Ipv4Address([r[0], r[1], r[2], r[3]]);
                NETWORK.lock().dns_add_ttl(name, ip, ttl);
                DnsStepAny::Done(IpAddr::V4(ip))
            }
            Some(DnsReply::Answer(r, ttl)) => {
                let mut a = [0u8; 16];
                a.copy_from_slice(&r[..16]);
                dns6_store(name, Some(Ipv6Address(a)), ttl);
                DnsStepAny::Done(IpAddr::V6(Ipv6Address(a)))
            }
            _ => {
                if qtype == QTYPE_AAAA {
                    dns6_store(name, None, DNS_NEG_TTL_SECS);
                }
                DnsStepAny::Failed
            }
        };
    }
    if resends < DNS_MAX_RESENDS && now.wrapping_sub(last_tx) > crate::kernel::interrupts::ms_to_ticks(DNS_RESEND_MS) {
        // Same xid + port, so a late answer to an earlier copy still matches.
        send_dns_query(server, src_port, xid, name, qtype);
        let mut t = DNS_TABLE.lock();
        if let Some(p) = t.iter_mut().find(|p| p.pid == pid) {
            p.last_tx = now;
            p.resends += 1;
        }
    }
    if now.wrapping_sub(start) > timeout_ticks {
        DNS_TABLE.lock().retain(|p| p.pid != pid);
        if qtype == QTYPE_AAAA {
            dns6_store(name, None, DNS_NEG_TTL_SECS);
        }
        return DnsStepAny::Failed;
    }
    DnsStepAny::Pending
}

// ── UDP transmit + synchronous request/reply ──────────────────────────────────

/// Build a complete Ethernet frame around a payload.
fn build_eth_frame(dst_mac: MacAddress, src_mac: MacAddress, ethertype: u16, payload: &[u8]) -> Vec<u8> {
    let mut frame = Vec::with_capacity(EthernetHeader::HEADER_SIZE + payload.len());
    frame.extend_from_slice(&dst_mac.0);
    frame.extend_from_slice(&src_mac.0);
    frame.extend_from_slice(&ethertype.to_be_bytes());
    frame.extend_from_slice(payload);
    frame
}

/// One's-complement transport checksum over an IPv4 pseudo-header + segment.
/// Works for both UDP and TCP (just pass the right protocol number).
fn transport_checksum(src: Ipv4Address, dst: Ipv4Address, protocol: u8, segment: &[u8]) -> u16 {
    let mut buf = Vec::with_capacity(12 + segment.len());
    buf.extend_from_slice(&src.0);
    buf.extend_from_slice(&dst.0);
    buf.push(0);
    buf.push(protocol);
    buf.extend_from_slice(&(segment.len() as u16).to_be_bytes());
    buf.extend_from_slice(segment);
    IcmpHeader::calculate_checksum(&buf)
}

/// Build an IPv4+UDP datagram (no Ethernet header) with a correct checksum.
fn build_udp_packet(
    src_ip: Ipv4Address,
    dst_ip: Ipv4Address,
    src_port: u16,
    dst_port: u16,
    payload: &[u8],
) -> Vec<u8> {
    let udp_len = UdpHeader::HEADER_SIZE + payload.len();
    // UDP header with a zero checksum placeholder, then payload.
    let mut udp = Vec::with_capacity(udp_len);
    udp.extend_from_slice(&src_port.to_be_bytes());
    udp.extend_from_slice(&dst_port.to_be_bytes());
    udp.extend_from_slice(&(udp_len as u16).to_be_bytes());
    udp.extend_from_slice(&[0, 0]); // checksum placeholder
    udp.extend_from_slice(payload);
    // Real UDP checksum over the pseudo-header (0x0000 → 0xFFFF per RFC 768).
    let mut csum = transport_checksum(src_ip, dst_ip, Ipv4Header::PROTOCOL_UDP, &udp);
    if csum == 0 {
        csum = 0xffff;
    }
    udp[6] = (csum >> 8) as u8;
    udp[7] = (csum & 0xff) as u8;

    let iph = Ipv4Header::new(src_ip, dst_ip, Ipv4Header::PROTOCOL_UDP, udp.len());
    let mut pkt = iph.to_bytes();
    pkt.extend_from_slice(&udp);
    pkt
}

/// Validate a received UDP datagram: `length` within the IP payload (`ip_payload`
/// = UDP header onward, bounded by the IP total_length) and, when the sender
/// supplied one (nonzero), a correct pseudo-header checksum.
fn udp_checksum_ok(iph: &Ipv4Header, ip_payload: &[u8], udp: &UdpHeader) -> bool {
    let len = udp.length as usize;
    if len < UdpHeader::HEADER_SIZE || len > ip_payload.len() {
        return false;
    }
    udp.checksum == 0
        || transport_checksum(iph.src_ip, iph.dest_ip, Ipv4Header::PROTOCOL_UDP, &ip_payload[..len]) == 0
}

/// A connected UDP socket only accepts datagrams from its connected peer.
fn udp_peer_ok(s: &Socket, src: IpAddr, src_port: u16) -> bool {
    s.remote.is_unspecified() || s.remote_port == 0 || (s.remote == src && s.remote_port == src_port)
}

/// Send a UDP datagram to (dst_ip:dst_port) from src_port and wait for a reply
/// back to src_port, returning (reply_src_ip, reply_src_port, payload).
///
/// `match_fn(src_ip, src_port, payload)` lets the caller accept only the expected
/// reply (e.g. the resolver's DNS answer to this transaction), so stray or
/// spoofed datagrams don't satisfy the request. Blocking (bounded): polls the
/// stack honoring the PIT-tick deadline and Ctrl-C. Kernel-context callers only.
pub fn udp_request(
    dst_ip: Ipv4Address,
    dst_port: u16,
    src_port: u16,
    payload: &[u8],
    timeout_ticks: u64,
    match_fn: impl Fn(Ipv4Address, u16, &[u8]) -> bool,
) -> Result<(Ipv4Address, u16, Vec<u8>), &'static str> {
    let route = route_output(dst_ip).ok_or("network unreachable")?;
    if !route.local && !rtl8139::is_up() {
        return Err("NIC not initialised");
    }
    if !route.local {
        route_mac_blocking(&route).ok_or("no route to host (ARP failed)")?;
    }
    udp_send_to(IpAddr::V4(dst_ip), dst_port, src_port, payload).map_err(|_| "transmit failed")?;
    let start = get_ticks();
    let pred = |f: &[u8]| match udp_of_frame(f) {
        Some((IpAddr::V4(sip), sport, dport, data)) => dport == src_port && match_fn(sip, sport, data),
        _ => false,
    };
    loop {
        if let Some(f) = poll_take(&pred) {
            if let Some((IpAddr::V4(sip), sport, _, data)) = udp_of_frame(&f) {
                return Ok((sip, sport, data.to_vec()));
            }
        }
        if get_ticks().wrapping_sub(start) > timeout_ticks {
            return Err("request timed out");
        }
        if crate::shell::interrupt_requested() {
            return Err("interrupted");
        }
        core::hint::spin_loop();
    }
}

// ── Generic L3/L4 output ──────────────────────────────────────────────────────

/// Outcome of handing a packet to the IP layer.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TxResult {
    /// On the wire (or looped back).
    Sent,
    /// Parked until ARP / Neighbor Discovery resolves the next hop.
    Pending,
    NoRoute,
    Failed,
}

#[inline]
pub(crate) fn rtl8139_up() -> bool {
    rtl8139::is_up()
}

/// One's-complement checksum over the IPv4 or IPv6 pseudo-header + `seg`.
pub(crate) fn l4_checksum(src: IpAddr, dst: IpAddr, proto: u8, seg: &[u8]) -> u16 {
    match (src, dst) {
        (IpAddr::V4(s), IpAddr::V4(d)) => transport_checksum(s, d, proto, seg),
        (IpAddr::V6(s), IpAddr::V6(d)) => {
            let mut buf = Vec::with_capacity(40 + seg.len());
            buf.extend_from_slice(&s.0);
            buf.extend_from_slice(&d.0);
            buf.extend_from_slice(&(seg.len() as u32).to_be_bytes());
            buf.extend_from_slice(&[0, 0, 0, proto]);
            buf.extend_from_slice(seg);
            IcmpHeader::calculate_checksum(&buf)
        }
        _ => 0xffff,
    }
}

/// Source address this host uses to reach `dst` (None = unreachable).
pub fn select_src(dst: IpAddr) -> Option<IpAddr> {
    match dst {
        IpAddr::V4(d) => {
            let r = route_output(d)?;
            if !r.local && !rtl8139::is_up() {
                return None;
            }
            Some(IpAddr::V4(r.src_ip))
        }
        IpAddr::V6(d) => ipv6::select_src(d).map(IpAddr::V6),
    }
}

/// Frames waiting for their next hop's link-layer address:
/// (next hop, frame with a zero destination MAC, tick queued).
static NEIGH_WAIT: Mutex<Vec<(IpAddr, Vec<u8>, u64)>> = Mutex::new(Vec::new());
const NEIGH_WAIT_CAP: usize = 64;

fn neigh_park(hop: IpAddr, frame: Vec<u8>) {
    let mut q = NEIGH_WAIT.lock();
    if q.len() >= NEIGH_WAIT_CAP {
        q.remove(0);
    }
    q.push((hop, frame, get_ticks()));
}

/// ARP / NDP learned `ip` → `mac`: transmit everything parked for it.
pub(crate) fn neigh_resolved(ip: IpAddr, mac: MacAddress) {
    let ready: Vec<Vec<u8>> = {
        let mut q = NEIGH_WAIT.lock();
        let mut out = Vec::new();
        q.retain_mut(|(h, f, _)| {
            if *h == ip {
                f[0..6].copy_from_slice(&mac.0);
                out.push(core::mem::take(f));
                false
            } else {
                true
            }
        });
        out
    };
    for f in ready {
        nic_tx(&f);
    }
}

fn neigh_wait_expire(now: u64) {
    let ttl = crate::kernel::interrupts::ms_to_ticks(3000);
    let mut q = NEIGH_WAIT.lock();
    if !q.is_empty() {
        q.retain(|(_, _, t)| now.wrapping_sub(*t) <= ttl);
    }
}

/// Wrap an L4 payload (checksum already computed for `src`) in IPv4/IPv6 +
/// Ethernet and transmit it, resolving the next hop without blocking.
pub fn ip_send(src: IpAddr, dst: IpAddr, proto: u8, l4: &[u8]) -> TxResult {
    ip_send_ttl(src, dst, proto, l4, 64)
}

/// `ip_send` with an explicit TTL / hop limit. IPv4 packets larger than the
/// eth0 MTU are sent as fragments (DF cleared); loopback never fragments.
pub fn ip_send_ttl(src: IpAddr, dst: IpAddr, proto: u8, l4: &[u8], ttl: u8) -> TxResult {
    stats::inc(stats::IP_OUT_REQUESTS);
    match (src, dst) {
        (IpAddr::V4(s), IpAddr::V4(d)) => {
            let Some(r) = route_output(d) else { return TxResult::NoRoute };
            if Ipv4Header::HEADER_SIZE + l4.len() > 65535 {
                stats::inc(stats::IP_FRAG_FAILS);
                return TxResult::Failed;
            }
            let mut ip = Ipv4Header::new(s, d, proto, l4.len());
            ip.identification = net_random64() as u16;
            ip.ttl = ttl.max(1);
            let big = !r.local && Ipv4Header::HEADER_SIZE + l4.len() > ipv4frag::ETH_MTU;
            if big {
                ip.flags_fragment = 0; // we fragment our own datagram
            }
            let mut pkt = ip.to_bytes();
            pkt.extend_from_slice(l4);
            if big {
                return ipv4_send_fragments(&r, d, &pkt);
            }
            if r.local {
                return if nic_tx(&build_eth_frame(r.src_mac, r.src_mac, EthernetHeader::ETHERTYPE_IPV4, &pkt)) {
                    TxResult::Sent
                } else {
                    TxResult::Failed
                };
            }
            if !rtl8139::is_up() {
                return TxResult::NoRoute;
            }
            let mac = if d == Ipv4Address::BROADCAST { Some(MacAddress::BROADCAST) } else { arp_lookup(r.next_hop) };
            match mac {
                Some(m) => {
                    if nic_tx(&build_eth_frame(m, r.src_mac, EthernetHeader::ETHERTYPE_IPV4, &pkt)) {
                        TxResult::Sent
                    } else {
                        TxResult::Failed
                    }
                }
                None => {
                    neigh_park(IpAddr::V4(r.next_hop), build_eth_frame(MacAddress::ZERO, r.src_mac, EthernetHeader::ETHERTYPE_IPV4, &pkt));
                    arp_kick(r.next_hop);
                    TxResult::Pending
                }
            }
        }
        (IpAddr::V6(s), IpAddr::V6(d)) => {
            let Some(r) = ipv6::route6(d) else { return TxResult::NoRoute };
            let pkt = ipv6::build_packet(s, d, proto, ttl.max(1), l4);
            if r.local {
                return if nic_tx(&build_eth_frame(r.src_mac, r.src_mac, EthernetHeader::ETHERTYPE_IPV6, &pkt)) {
                    TxResult::Sent
                } else {
                    TxResult::Failed
                };
            }
            if !rtl8139::is_up() {
                return TxResult::NoRoute;
            }
            match ipv6::neigh_lookup(r.next_hop) {
                Some(m) => {
                    if nic_tx(&build_eth_frame(m, r.src_mac, EthernetHeader::ETHERTYPE_IPV6, &pkt)) {
                        TxResult::Sent
                    } else {
                        TxResult::Failed
                    }
                }
                None => {
                    neigh_park(IpAddr::V6(r.next_hop), build_eth_frame(MacAddress::ZERO, r.src_mac, EthernetHeader::ETHERTYPE_IPV6, &pkt));
                    ipv6::solicit(r.next_hop);
                    TxResult::Pending
                }
            }
        }
        _ => TxResult::Failed,
    }
}

/// Transmit an oversized IPv4 packet as fragments over `r` (eth0).
fn ipv4_send_fragments(r: &OutRoute, d: Ipv4Address, pkt: &[u8]) -> TxResult {
    let Some(frags) = ipv4frag::fragment(pkt, ipv4frag::ETH_MTU) else {
        stats::inc(stats::IP_FRAG_FAILS);
        return TxResult::Failed;
    };
    if !rtl8139::is_up() {
        return TxResult::NoRoute;
    }
    stats::inc(stats::IP_FRAG_OKS);
    stats::add(stats::IP_FRAG_CREATES, frags.len() as u64);
    let mac = if d == Ipv4Address::BROADCAST { Some(MacAddress::BROADCAST) } else { arp_lookup(r.next_hop) };
    match mac {
        Some(m) => {
            let mut ok = true;
            for f in frags {
                ok &= nic_tx(&build_eth_frame(m, r.src_mac, EthernetHeader::ETHERTYPE_IPV4, &f));
            }
            if ok { TxResult::Sent } else { TxResult::Failed }
        }
        None => {
            for f in frags {
                neigh_park(IpAddr::V4(r.next_hop), build_eth_frame(MacAddress::ZERO, r.src_mac, EthernetHeader::ETHERTYPE_IPV4, &f));
            }
            arp_kick(r.next_hop);
            TxResult::Pending
        }
    }
}

/// Build a UDP datagram (header + payload, checksum for `src`→`dst`).
fn build_udp(src: IpAddr, dst: IpAddr, sport: u16, dport: u16, payload: &[u8]) -> Vec<u8> {
    let len = UdpHeader::HEADER_SIZE + payload.len();
    let mut u = Vec::with_capacity(len);
    u.extend_from_slice(&sport.to_be_bytes());
    u.extend_from_slice(&dport.to_be_bytes());
    u.extend_from_slice(&(len as u16).to_be_bytes());
    u.extend_from_slice(&[0, 0]);
    u.extend_from_slice(payload);
    let mut c = l4_checksum(src, dst, Ipv4Header::PROTOCOL_UDP, &u);
    if c == 0 {
        c = 0xffff;
    }
    u[6] = (c >> 8) as u8;
    u[7] = c as u8;
    u
}

/// Send one datagram from this host's chosen source address (non-blocking).
pub fn udp_send_to(dst: IpAddr, dport: u16, sport: u16, payload: &[u8]) -> Result<(), SockErr> {
    let src = select_src(dst).ok_or(SockErr::NetUnreach)?;
    let u = build_udp(src, dst, sport, dport, payload);
    match ip_send(src, dst, Ipv4Header::PROTOCOL_UDP, &u) {
        TxResult::Sent | TxResult::Pending => {
            stats::inc(stats::UDP_OUT_DATAGRAMS);
            Ok(())
        }
        TxResult::NoRoute => Err(SockErr::NetUnreach),
        TxResult::Failed => Err(SockErr::Io),
    }
}

// ── Socket layer entry points (non-blocking; see syscall/net.rs) ──────────────

/// Tear down a socket by id: UDP/raw immediately, TCP through a graceful
/// close (the connection is orphaned and finishes its FIN exchange).
pub fn close_socket(id: u32) {
    let ty = NETWORK.lock().get_socket(id).map(|s| s.socket_type);
    match ty {
        Some(SocketType::Tcp) => tcp::tcp_abandon(id),
        Some(SocketType::Unix) => unix::close(id),
        Some(_) => NETWORK.lock().close_socket(id),
        None => {}
    }
}

/// close() on a TCP fd (kept for `sys_close`): start the graceful teardown.
pub fn tcp_close(id: u32) {
    tcp::tcp_abandon(id);
}

/// Largest UDP payload: IPv4 datagrams are fragmented up to the 64 KiB IP
/// limit; IPv6 has no fragmentation support (one MTU).
const UDP_MAX_V4: usize = 65535 - 20 - 8;
const UDP_MAX_V6: usize = 1452;

/// Send the data on a connected UDP socket. Allocates an ephemeral source port
/// on first send if the socket isn't explicitly bound.
pub fn udp_send(id: u32, data: &[u8]) -> Result<usize, SockErr> {
    udp_sendto(id, None, data)
}

/// sendto(): one datagram to `to` (None = the connected peer).
pub fn udp_sendto(id: u32, to: Option<(IpAddr, u16)>, data: &[u8]) -> Result<usize, SockErr> {
    let (dst, dport, sport, bound, ttl) = {
        let mut net = NETWORK.lock();
        let s = net.get_socket(id).ok_or(SockErr::BadSock)?;
        if data.len() > if s.v6 { UDP_MAX_V6 } else { UDP_MAX_V4 } {
            return Err(SockErr::MsgSize);
        }
        let need_port = s.local_port == 0;
        let new_port = if need_port { Some(net.alloc_ephemeral_port()) } else { None };
        let s = net.get_socket_mut(id).ok_or(SockErr::BadSock)?;
        let (dst, dport) = match to {
            Some((a, p)) => {
                if a.is_v6() != s.v6 || p == 0 {
                    return Err(SockErr::Inval);
                }
                (a, p)
            }
            None => {
                if s.remote.is_unspecified() || s.remote_port == 0 {
                    return Err(SockErr::NotConn);
                }
                // A connected socket reports a pending ICMP error on send too.
                if let Some(e) = s.icmp_err.take() {
                    return Err(e);
                }
                (s.remote, s.remote_port)
            }
        };
        if let Some(p) = new_port {
            s.local_port = p;
        }
        (dst, dport, s.local_port, s.local, s.ttl)
    };
    let src = if bound.is_unspecified() { select_src(dst).ok_or(SockErr::NetUnreach)? } else { bound };
    let u = build_udp(src, dst, sport, dport, data);
    match ip_send_ttl(src, dst, Ipv4Header::PROTOCOL_UDP, &u, ttl) {
        TxResult::Sent | TxResult::Pending => {}
        TxResult::NoRoute => return Err(SockErr::NetUnreach),
        TxResult::Failed => return Err(SockErr::Io),
    }
    stats::inc(stats::UDP_OUT_DATAGRAMS);
    if let Some(s) = NETWORK.lock().get_socket_mut(id) {
        s.stats.tx_packets += 1;
        s.stats.tx_bytes += data.len() as u64;
    }
    Ok(data.len())
}

/// Pop one received datagram (non-blocking).
pub fn udp_recv(id: u32) -> Result<Vec<u8>, SockErr> {
    udp_recv_from(id, false).map(|(d, _, _)| d)
}

/// recvfrom(): one datagram and its sender (non-blocking). A pending ICMP
/// error (port unreachable → Refused, …) is reported first, once.
pub fn udp_recv_from(id: u32, peek: bool) -> Result<(Vec<u8>, IpAddr, u16), SockErr> {
    let mut net = NETWORK.lock();
    let s = net.get_socket_mut(id).ok_or(SockErr::BadSock)?;
    if let Some(e) = s.icmp_err.take() {
        return Err(e);
    }
    let from = s.rx_from.front().copied().unwrap_or((IpAddr::unspecified(s.v6), 0));
    if peek {
        if let Some(d) = s.rx_buffer.front() {
            return Ok((d.clone(), from.0, from.1));
        }
    } else if let Some(d) = s.rx_buffer.pop_front() {
        s.rx_from.pop_front();
        return Ok((d, from.0, from.1));
    }
    if s.local_port == 0 {
        return Err(SockErr::Inval);
    }
    Err(SockErr::Again)
}

/// UDP readiness bits.
pub fn udp_poll(id: u32) -> Result<i64, SockErr> {
    let net = NETWORK.lock();
    let s = net.get_socket(id).ok_or(SockErr::BadSock)?;
    let err = s.icmp_err.is_some();
    Ok(if s.rx_buffer.is_empty() && !err { 0 } else { 1 } | 2 | if err { 8 } else { 0 })
}

/// Bind a socket to a local address/port. TCP and UDP ports are separate
/// namespaces; a port is "in use" if another socket of the same type and
/// family holds it as a listener or plain bound socket (accepted / connected
/// TCP children sharing a listener's port do not count).
pub fn sock_bind(id: u32, addr: IpAddr, port: u16) -> Result<(), SockErr> {
    if !addr.is_unspecified() {
        let ours = match addr {
            IpAddr::V4(a) => is_local_addr(a),
            IpAddr::V6(a) => ipv6::is_local6(a),
        };
        if !ours {
            return Err(SockErr::Inval);
        }
    }
    let mut net = NETWORK.lock();
    let (st, v6) = {
        let s = net.get_socket(id).ok_or(SockErr::BadSock)?;
        (s.socket_type, s.v6)
    };
    if v6 != addr.is_v6() {
        return Err(SockErr::Inval);
    }
    let reuse = net.get_socket(id).map_or(false, |s| s.reuse_addr);
    // SO_REUSEADDR (set on both sockets) lets UDP sockets share a port and a
    // TCP socket bind next to another bound-but-idle one; a TCP listener
    // always owns its port.
    if port != 0
        && net.sockets.iter().any(|o| {
            o.id != id
                && o.socket_type == st
                && o.v6 == v6
                && o.local_port == port
                && (if st == SocketType::Udp {
                    !(reuse && o.reuse_addr)
                } else {
                    o.state == SocketState::Listen
                        || (o.state == SocketState::Closed && o.remote_port == 0 && !o.tcb.orphan && !(reuse && o.reuse_addr))
                })
                && (o.local.is_unspecified() || addr.is_unspecified() || o.local == addr)
        })
    {
        return Err(SockErr::AddrInUse);
    }
    let s = net.get_socket_mut(id).ok_or(SockErr::BadSock)?;
    if s.state != SocketState::Closed && st == SocketType::Tcp {
        return Err(SockErr::Inval);
    }
    s.local = addr;
    s.local_port = port;
    Ok(())
}

/// Record a UDP socket's default peer.
pub fn udp_connect(id: u32, addr: IpAddr, port: u16) -> Result<(), SockErr> {
    let mut net = NETWORK.lock();
    // Autobind an ephemeral port (as Linux does) so replies — and ICMP errors
    // — can be received before the first send.
    let unbound = net.get_socket(id).ok_or(SockErr::BadSock)?.local_port == 0;
    let eph = if unbound { net.alloc_ephemeral_port() } else { 0 };
    let s = net.get_socket_mut(id).ok_or(SockErr::BadSock)?;
    if s.v6 != addr.is_v6() {
        return Err(SockErr::Inval);
    }
    if unbound {
        s.local_port = eph;
    }
    s.remote = addr;
    s.remote_port = port;
    s.state = SocketState::Established;
    Ok(())
}

/// One socket's netstat row: (id, proto, v6, state code, flags, local, lport,
/// remote, rport, rx queued, tx queued).
pub fn socket_table() -> Vec<(u32, u8, bool, u8, u8, IpAddr, u16, IpAddr, u16, u32, u32)> {
    let net = NETWORK.lock();
    net.sockets
        .iter()
        .filter(|s| s.socket_type != SocketType::Raw)
        .map(|s| {
            if let Some(u) = s.unix.as_ref() {
                // AF_UNIX: proto 0, "address" = first 16 bytes of the bound
                // (or, for an accepted/connected socket, the peer's) path.
                let mut a = [0u8; 16];
                let p = u.path.as_deref().or(u.peer_path.as_deref()).unwrap_or("");
                let n = p.len().min(16);
                a[..n].copy_from_slice(&p.as_bytes()[..n]);
                let state = if u.listening { 1 } else if u.connected { 4 } else { 0 };
                let rxq = (u.rx.len() + u.dgrams.iter().map(|d| d.1.len()).sum::<usize>()) as u32;
                return (s.id, 0u8, false, state, if u.stream { 0 } else { 4 }, IpAddr::V6(Ipv6Address(a)), 0, IpAddr::V6(Ipv6Address::UNSPECIFIED), 0, rxq, 0);
            }
            let tcp = s.socket_type == SocketType::Tcp;
            let state = if tcp {
                match s.state {
                    SocketState::Closed => 0,
                    SocketState::Listen => 1,
                    SocketState::SynSent => 2,
                    SocketState::SynReceived => 3,
                    SocketState::Established => 4,
                    SocketState::FinWait1 => 5,
                    SocketState::FinWait2 => 6,
                    SocketState::CloseWait => 7,
                    SocketState::Closing => 8,
                    SocketState::LastAck => 9,
                    SocketState::TimeWait => 10,
                }
            } else if s.local_port != 0 {
                4
            } else {
                0
            };
            let flags = (s.tcb.orphan as u8) | (((s.tcb.parent != 0) as u8) << 1);
            let (rxq, txq) = if tcp {
                (s.tcb.rcv_buf.len() as u32, s.tcb.snd_buf.len() as u32)
            } else {
                (s.rx_buffer.iter().map(|d| d.len()).sum::<usize>() as u32, 0)
            };
            (
                s.id,
                if tcp { 6 } else { 17 },
                s.v6,
                state,
                flags,
                s.local,
                s.local_port,
                s.remote,
                s.remote_port,
                rxq,
                txq,
            )
        })
        .collect()
}

/// Bring a named interface up or down. Returns true if the interface exists.
/// Used by the tray Wi-Fi toggle and `ifconfig <iface> up|down`. When an
/// interface is Down the stack has no usable egress (TX picks the first Up
/// interface), so traffic fails cleanly — exactly the "Wi-Fi off" behaviour.
pub fn set_link(name: &str, up: bool) -> bool {
    let mut net = NETWORK.lock();
    match net.interfaces.iter_mut().find(|i| i.name == name) {
        Some(iface) => {
            if up {
                iface.up();
            } else {
                iface.down();
            }
            true
        }
        None => false,
    }
}

/// eth0's IPv4 configuration: (ip, netmask, gateway, dns, from_dhcp).
pub fn eth0_config() -> Option<(Ipv4Address, Ipv4Address, Ipv4Address, Ipv4Address, bool)> {
    let net = NETWORK.lock();
    let i = net.interfaces.iter().find(|i| i.name == "eth0")?;
    Some((i.ip, i.netmask, i.gateway, net.dns_server, net.dhcp_managed))
}

/// Manually configure eth0 (static IPv4). Rejects nonsense rather than
/// half-applying it: the address must be a unicast host address, the mask
/// contiguous (/1../30), the host part neither all-zeros nor all-ones, the
/// gateway (if set) inside the subnet, and a DNS server given.
pub fn set_static_config(ip: Ipv4Address, mask: Ipv4Address, gw: Ipv4Address, dns: Ipv4Address) -> bool {
    let ipu = u32::from_be_bytes(ip.0);
    let m = u32::from_be_bytes(mask.0);
    let gwu = u32::from_be_bytes(gw.0);
    let contiguous = m != 0 && m.leading_ones() + m.trailing_zeros() == 32 && m.leading_ones() <= 30;
    let first = ip.0[0];
    let unicast = first != 0 && first != 127 && first < 224;
    let host = ipu & !m;
    if !contiguous || !unicast || host == 0 || host == !m || dns == Ipv4Address::ZERO {
        return false;
    }
    if gwu != 0 && (gwu & m != ipu & m || gwu == ipu) {
        return false;
    }
    let mut net = NETWORK.lock();
    let Some(iface) = net.interfaces.iter_mut().find(|i| i.name == "eth0") else {
        return false;
    };
    let (old_ip, old_mask) = (iface.ip, iface.netmask);
    iface.ip = ip;
    iface.netmask = mask;
    iface.gateway = gw;
    refresh_eth0_routes(&mut net, old_ip, old_mask, ip, mask, gw);
    net.dns_server = dns;
    net.dhcp_managed = false;
    net.dns_cache.clear();
    true
}

/// Set the recursive DNS resolver (keeps the address configuration, and the
/// DHCP/static mode, as they are). Flushes cached wire answers.
pub fn set_dns(dns: Ipv4Address) -> bool {
    let first = dns.0[0];
    if dns == Ipv4Address::ZERO || dns == Ipv4Address::BROADCAST || first >= 224 {
        return false;
    }
    let mut net = NETWORK.lock();
    net.dns_server = dns;
    net.dns_cache.retain(|e| e.expires == 0);
    net.dns6_cache.clear();
    true
}

/// Report whether a named interface is currently Up.
pub fn link_is_up(name: &str) -> bool {
    NETWORK
        .lock()
        .interfaces
        .iter()
        .find(|i| i.name == name)
        .map(|i| i.state == InterfaceState::Up)
        .unwrap_or(false)
}

/// Re-run the DHCP DORA exchange to refresh eth0's lease. Blocking (bounded by
/// `dhcp_configure`'s own retry budget); call via `with_blocking_net`.
pub fn dhcp_renew() -> bool {
    dhcp_configure()
}

