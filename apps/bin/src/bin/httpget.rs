//! `httpget` — fetch a URL over real TCP (optionally TLS 1.3) and print the
//! raw response.
//!
//! Usage: httpget [-k] <url>          e.g. httpget https://example.com/
//!        httpget [-k] <host> [path]  (plain HTTP, port 80)
//!
//!   -k   https: skip certificate verification (insecure)
//!
//! Exercises the full BSD socket path: socket() → connect() (TCP 3-way
//! handshake) → [TLS 1.3 handshake + certificate validation] → send() (HTTP
//! request) → recv() loop → close(). The host is resolved via real DNS-over-UDP.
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
#[path = "../tls.rs"]
mod tls;

use alloc::vec;
use alloc::vec::Vec;
use util::{ip_str, out, outln};

struct Target<'a> {
    https: bool,
    host: &'a [u8],
    port: u16,
    path: &'a [u8],
}

fn strip_prefix_ci<'a>(s: &'a [u8], p: &[u8]) -> Option<&'a [u8]> {
    if s.len() >= p.len() && s[..p.len()].eq_ignore_ascii_case(p) {
        Some(&s[p.len()..])
    } else {
        None
    }
}

/// Parse `[http[s]://]host[:port][/path]`.
fn parse_target<'a>(arg: &'a [u8], path_arg: Option<&'a [u8]>) -> Option<Target<'a>> {
    let (https, rest) = if let Some(r) = strip_prefix_ci(arg, b"https://") {
        (true, r)
    } else if let Some(r) = strip_prefix_ci(arg, b"http://") {
        (false, r)
    } else {
        (false, arg)
    };
    let (hostport, path): (&[u8], &[u8]) = match rest.iter().position(|&c| c == b'/') {
        Some(p) => (&rest[..p], &rest[p..]),
        None => (rest, path_arg.unwrap_or(b"/")),
    };
    let (host, port) = match hostport.iter().position(|&c| c == b':') {
        Some(p) => (&hostport[..p], util::parse_usize(&hostport[p + 1..])? as u16),
        None => (hostport, if https { 443 } else { 80 }),
    };
    if host.is_empty() {
        return None;
    }
    Some(Target { https, host, port, path })
}

fn err(msg: &str) -> i32 {
    sys::write(sys::STDERR, b"httpget: ");
    sys::write(sys::STDERR, msg.as_bytes());
    sys::write(sys::STDERR, b"\r\n");
    1
}

#[no_mangle]
pub extern "C" fn rust_main(argc: usize, argv: *const *const u8) -> i32 {
    let mut args = util::argv_rest(argc, argv);
    let mut verify = true;
    args.retain(|a| {
        if *a == b"-k" || *a == b"--insecure" {
            verify = false;
            false
        } else {
            true
        }
    });
    if args.is_empty() {
        outln("Usage: httpget [-k] <url>   |   httpget <host> [path]");
        return 1;
    }
    let t = match parse_target(args[0], args.get(1).copied()) {
        Some(t) => t,
        None => return err("malformed URL"),
    };

    // Resolve the host (dotted-quad or real DNS).
    let ip = match sys::net_resolve(&util::cstr(t.host)) {
        Some(ip) => ip,
        None => {
            out("httpget: cannot resolve ");
            sys::write(sys::STDERR, t.host);
            outln("");
            return 1;
        }
    };
    out("Connecting to ");
    out(&ip_str(ip));
    out(":");
    out(&util::u64_str(t.port as u64));
    outln(" ...");

    let fd = sys::socket(sys::AF_INET, sys::SOCK_STREAM, 0);
    if fd < 0 {
        return err("socket() failed");
    }
    let rc = sys::connect(fd, ip, t.port);
    if rc < 0 {
        out("httpget: connect() failed (");
        out(&util::u64_str((-rc) as u64));
        outln(")");
        sys::close(fd);
        return 1;
    }

    // Build "GET <path> HTTP/1.0\r\nHost: <host>\r\nConnection: close\r\n\r\n".
    let mut req: Vec<u8> = Vec::new();
    req.extend_from_slice(b"GET ");
    req.extend_from_slice(t.path);
    req.extend_from_slice(b" HTTP/1.0\r\nHost: ");
    req.extend_from_slice(t.host);
    req.extend_from_slice(b"\r\nUser-Agent: mikro-httpget/1.1\r\nConnection: close\r\n\r\n");

    let total = if t.https {
        let host = match core::str::from_utf8(t.host) {
            Ok(h) => h,
            Err(_) => {
                sys::close(fd);
                return err("bad host name");
            }
        };
        outln("Connected. TLS 1.3 handshake...");
        let mut conn = match tls::connect(fd, host, verify) {
            Ok(c) => c,
            Err(e) => {
                sys::close(fd);
                return err(&tls::error_message(e));
            }
        };
        out("[");
        out(&tls::summary(conn.info()));
        outln("]");
        if verify && !tls::clock_ok() {
            outln("[warning: system clock unset; certificate dates not checked]");
        }
        if let Err(e) = conn.write(&req) {
            sys::close(fd);
            return err(&tls::error_message(e));
        }
        let mut buf = vec![0u8; 4096];
        let mut total = 0usize;
        loop {
            match conn.read(&mut buf) {
                Ok(0) => break,
                Ok(n) => {
                    sys::write(sys::STDOUT, &buf[..n]);
                    total += n;
                }
                Err(e) => {
                    out("\r\n[httpget: ");
                    out(&tls::error_message(e));
                    outln("]");
                    break;
                }
            }
        }
        conn.close();
        total
    } else {
        outln("Connected. Sending request...");
        if sys::send(fd, &req) < 0 {
            sys::close(fd);
            return err("send() failed");
        }
        // Read the response until the peer closes (recv returns 0).
        let mut buf = vec![0u8; 2048];
        let mut total = 0usize;
        loop {
            let n = sys::recv(fd, &mut buf);
            if n == 0 {
                break; // peer closed
            }
            if n < 0 {
                if n == -11 {
                    outln("\r\n[httpget: recv timed out]");
                } else {
                    out("\r\n[httpget: recv error ");
                    out(&util::u64_str((-n) as u64));
                    outln("]");
                }
                break;
            }
            let n = n as usize;
            sys::write(sys::STDOUT, &buf[..n]);
            total += n;
        }
        total
    };
    sys::close(fd);
    out("\r\n[httpget: ");
    out(&util::u64_str(total as u64));
    outln(" bytes received]");
    0
}
