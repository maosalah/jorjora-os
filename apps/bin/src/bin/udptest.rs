//! `udptest` — resolve a hostname via a DNS query over a real UDP socket.
//!
//! Usage: udptest <hostname> [dns_server_ip]
//!
//! Unlike `nslookup` (which uses the kernel resolver), this builds a DNS A-query
//! itself and runs it through the BSD socket path: socket(DGRAM) → connect →
//! send → recv → close. Proves UDP datagram sockets end-to-end on the wire.
#![no_std]
#![no_main]
#![feature(alloc_error_handler)]

extern crate alloc;

#[path = "../sys.rs"]
mod sys;
#[path = "../rt.rs"]
mod rt;
#[path = "../util.rs"]
mod util;

use alloc::vec;
use alloc::vec::Vec;
use util::{ip_str, out, outln};

/// Build a minimal DNS A-record query for `host` with transaction id `xid`.
fn build_query(xid: u16, host: &[u8]) -> Vec<u8> {
    let mut q: Vec<u8> = Vec::new();
    q.extend_from_slice(&xid.to_be_bytes());
    q.extend_from_slice(&0x0100u16.to_be_bytes()); // RD
    q.extend_from_slice(&1u16.to_be_bytes());       // QDCOUNT
    q.extend_from_slice(&[0, 0, 0, 0, 0, 0]);       // AN/NS/AR = 0
    for label in host.split(|&b| b == b'.') {
        if label.is_empty() {
            continue;
        }
        q.push(label.len() as u8);
        q.extend_from_slice(label);
    }
    q.push(0);
    q.extend_from_slice(&1u16.to_be_bytes()); // QTYPE A
    q.extend_from_slice(&1u16.to_be_bytes()); // QCLASS IN
    q
}

/// Skip a (possibly compressed) DNS name; returns offset past it.
fn skip_name(msg: &[u8], mut pos: usize) -> Option<usize> {
    loop {
        let len = *msg.get(pos)?;
        if len & 0xc0 == 0xc0 {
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

/// Parse the first A record from a DNS response.
fn first_a(xid: u16, resp: &[u8]) -> Option<[u8; 4]> {
    if resp.len() < 12 || u16::from_be_bytes([resp[0], resp[1]]) != xid {
        return None;
    }
    let qd = u16::from_be_bytes([resp[4], resp[5]]) as usize;
    let an = u16::from_be_bytes([resp[6], resp[7]]) as usize;
    let mut pos = 12;
    for _ in 0..qd {
        pos = skip_name(resp, pos)?;
        pos += 4;
    }
    for _ in 0..an {
        pos = skip_name(resp, pos)?;
        if pos + 10 > resp.len() {
            return None;
        }
        let rtype = u16::from_be_bytes([resp[pos], resp[pos + 1]]);
        let rdlen = u16::from_be_bytes([resp[pos + 8], resp[pos + 9]]) as usize;
        pos += 10;
        if pos + rdlen > resp.len() {
            return None;
        }
        if rtype == 1 && rdlen == 4 {
            return Some([resp[pos], resp[pos + 1], resp[pos + 2], resp[pos + 3]]);
        }
        pos += rdlen;
    }
    None
}

#[no_mangle]
pub extern "C" fn rust_main(argc: usize, argv: *const *const u8) -> i32 {
    let args = util::argv_rest(argc, argv);
    if args.is_empty() {
        outln("Usage: udptest <hostname> [dns_server_ip]");
        return 1;
    }
    let host = args[0];
    let dns = if args.len() > 1 {
        match util::parse_ip(args[1]) {
            Some(ip) => ip,
            None => {
                outln("udptest: bad DNS server IP");
                return 1;
            }
        }
    } else {
        [10, 0, 2, 3] // QEMU SLIRP DNS forwarder
    };

    let fd = sys::socket(sys::AF_INET, sys::SOCK_DGRAM, 0);
    if fd < 0 {
        outln("udptest: socket() failed");
        return 1;
    }
    if sys::connect(fd, dns, 53) < 0 {
        outln("udptest: connect() failed");
        sys::close(fd);
        return 1;
    }

    let xid: u16 = 0x1234;
    let query = build_query(xid, host);
    if sys::send(fd, &query) < 0 {
        outln("udptest: send() failed");
        sys::close(fd);
        return 1;
    }

    let mut buf = vec![0u8; 512];
    let n = sys::recv(fd, &mut buf);
    sys::close(fd);
    if n <= 0 {
        outln("udptest: no response");
        return 1;
    }
    match first_a(xid, &buf[..n as usize]) {
        Some(ip) => {
            out("udptest: ");
            sys::write(sys::STDOUT, host);
            out(" -> ");
            outln(&ip_str(ip));
            0
        }
        None => {
            outln("udptest: no A record in response");
            1
        }
    }
}
