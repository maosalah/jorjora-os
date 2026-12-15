//! `tlsdemo` — TLS 1.3 handshake inspector.
//!
//! Usage: tlsdemo [-k] [-p port] <host>
//!        tlsdemo                 (no host: probe a few well-known sites)
//!
//! Connects to <host>:443 (or -p), runs a full TLS 1.3 handshake with
//! certificate-chain, host-name and validity verification against the
//! embedded root store, prints what was negotiated and how long each phase
//! took, then sends `HEAD / HTTP/1.0` over the encrypted channel and prints the
//! status line. `-k` skips certificate verification.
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

use alloc::string::String;
use alloc::vec::Vec;
use util::{ip_str, out, outln};

fn ms() -> i64 {
    sys::vdso_uptime_ms()
}

fn field(name: &str, value: &str) {
    out("  ");
    out(&util::pad_right(name, 14));
    outln(value);
}

fn fail(msg: &str) -> i32 {
    out("tlsdemo: ");
    outln(msg);
    1
}

#[no_mangle]
pub extern "C" fn rust_main(argc: usize, argv: *const *const u8) -> i32 {
    let args = util::argv_rest(argc, argv);
    let mut verify = true;
    let mut port: u16 = 443;
    let mut host: Option<&[u8]> = None;
    let mut i = 0;
    while i < args.len() {
        match args[i] {
            b"-k" => verify = false,
            b"-p" => {
                i += 1;
                port = match args.get(i).and_then(|p| util::parse_usize(p)) {
                    Some(p) if p > 0 && p < 65536 => p as u16,
                    _ => return fail("bad port"),
                };
            }
            a => host = Some(a),
        }
        i += 1;
    }
    match host {
        Some(h) => probe(h, port, verify),
        None => {
            outln("Usage: tlsdemo [-k] [-p port] <host>");
            outln("No host given: probing well-known HTTPS sites.");
            let mut failures = 0;
            for h in [&b"example.com"[..], b"www.google.com", b"github.com", b"letsencrypt.org"] {
                outln("");
                if probe(h, port, verify) != 0 {
                    failures += 1;
                }
            }
            out("tlsdemo: probe finished, failures=");
            outln(&util::u64_str(failures));
            if failures == 0 { 0 } else { 1 }
        }
    }
}

/// Connect, handshake, print the session, send HEAD /. Returns 0 on success.
fn probe(host_b: &[u8], port: u16, verify: bool) -> i32 {
    let host = match core::str::from_utf8(host_b) {
        Ok(h) => h,
        Err(_) => return fail("bad host name"),
    };

    let t0 = ms();
    let ip = match sys::net_resolve(&util::cstr(host_b)) {
        Some(ip) => ip,
        None => return fail("cannot resolve host"),
    };
    let t1 = ms();
    let fd = sys::socket(sys::AF_INET, sys::SOCK_STREAM, 0);
    if fd < 0 {
        return fail("socket() failed");
    }
    let rc = sys::connect(fd, ip, port);
    if rc < 0 {
        sys::close(fd);
        return fail("connect() failed");
    }
    let t2 = ms();
    out("Connected to ");
    out(host);
    out(" (");
    out(&ip_str(ip));
    out(":");
    out(&util::u64_str(port as u64));
    outln("), starting TLS 1.3 handshake...");

    let mut conn = match tls::connect(fd, host, verify) {
        Ok(c) => c,
        Err(e) => {
            sys::close(fd);
            return fail(&tls::error_message(e));
        }
    };
    let t3 = ms();

    let info = conn.info().clone();
    outln("Handshake complete:");
    field("protocol", "TLSv1.3");
    field("cipher suite", info.suite);
    field("key exchange", info.group);
    let scheme = match info.sig_scheme {
        0x0403 => "ecdsa_secp256r1_sha256",
        0x0503 => "ecdsa_secp384r1_sha384",
        0x0804 => "rsa_pss_rsae_sha256",
        0x0805 => "rsa_pss_rsae_sha384",
        0x0806 => "rsa_pss_rsae_sha512",
        0x0807 => "ed25519",
        _ => "?",
    };
    field("server sig", scheme);
    field("subject CN", &String::from_utf8_lossy(&info.subject_cn));
    field("issuer CN", &String::from_utf8_lossy(&info.issuer_cn));
    field("not after", &util::unix_to_date(info.not_after.clamp(0, u32::MAX as i64) as u32));
    field("chain length", &util::u64_str(info.chain_len as u64));
    if info.verified {
        let mut s = String::from("OK (anchored at ");
        s.push_str(info.root);
        s.push(')');
        if !tls::clock_ok() {
            s.push_str(" [clock unset: dates not checked]");
        }
        field("verification", &s);
    } else {
        field("verification", "SKIPPED (-k)");
    }

    // A tiny request over the encrypted channel.
    let mut req: Vec<u8> = Vec::new();
    req.extend_from_slice(b"HEAD / HTTP/1.0\r\nHost: ");
    req.extend_from_slice(host_b);
    req.extend_from_slice(b"\r\nUser-Agent: mikro-tlsdemo/1.0\r\nConnection: close\r\n\r\n");
    let mut status = String::from("(no response)");
    if conn.write(&req).is_ok() {
        let mut buf = [0u8; 512];
        if let Ok(n) = conn.read(&mut buf) {
            let line_end = buf[..n].iter().position(|&c| c == b'\r' || c == b'\n').unwrap_or(n);
            status = String::from_utf8_lossy(&buf[..line_end]).into_owned();
        }
    }
    let t4 = ms();
    conn.close();
    sys::close(fd);
    field("HTTP status", &status);

    if t0 >= 0 {
        let mut s = String::new();
        for (label, a, b) in [("dns ", t0, t1), (" tcp ", t1, t2), (" tls ", t2, t3), (" http ", t3, t4)] {
            s.push_str(label);
            s.push_str(&util::u64_str((b - a).max(0) as u64));
            s.push_str("ms");
        }
        field("timing", &s);
    }
    0
}
