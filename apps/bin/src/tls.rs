//! TLS glue for Ring-3 tools: runs the `mikro-tls` TLS 1.3 client over a
//! MikroOS TCP socket, with the kernel CSPRNG (`getrandom`) and the RTC.
//!
//! Included by a binary via `#[path = "../tls.rs"] mod tls;` next to `sys`
//! and `util` (referenced as `crate::sys` / `crate::util`).

#![allow(dead_code)]

use alloc::string::String;

pub use mikro_tls::{Error, SessionInfo, TlsClient};
use mikro_tls::{Config, Transport};

use crate::sys;
use crate::util;

/// A connected TCP socket as a TLS transport.
pub struct Sock {
    pub fd: i64,
}

/// Number of 5-second receive timeouts tolerated before giving up.
const RECV_RETRIES: u32 = 6;

impl Transport for Sock {
    fn send(&mut self, mut data: &[u8]) -> Result<(), Error> {
        while !data.is_empty() {
            let n = sys::send(self.fd, data);
            if n <= 0 {
                return Err(Error::Io);
            }
            data = &data[(n as usize).min(data.len())..];
        }
        Ok(())
    }

    fn recv(&mut self, buf: &mut [u8]) -> Result<usize, Error> {
        let mut tries = 0;
        loop {
            let n = sys::recv(self.fd, buf);
            if n >= 0 {
                return Ok(n as usize);
            }
            if n == -11 && tries < RECV_RETRIES {
                tries += 1;
                continue;
            }
            return Err(Error::Io);
        }
    }
}

fn rng(buf: &mut [u8]) -> bool {
    sys::getrandom_fill(buf)
}

/// Wall-clock time if the RTC looks sane (after 2024-01-01), else None (the
/// certificate validity check is then skipped and `clock_ok()` says so).
pub fn now() -> Option<i64> {
    let t = sys::gettime();
    if t > 1_704_067_200 {
        Some(t)
    } else {
        None
    }
}

pub fn clock_ok() -> bool {
    now().is_some()
}

/// Handshake over an already-connected socket. `verify = false` skips chain
/// and host-name validation (`-k`).
pub fn connect(fd: i64, host: &str, verify: bool) -> Result<TlsClient<Sock>, Error> {
    let roots = mikro_tls::roots::root_ders();
    let cfg = Config { roots: &roots, now: now(), verify };
    TlsClient::connect(Sock { fd }, host, &cfg, &mut rng)
}

/// Human-readable error, including the alert code for server alerts.
pub fn error_message(e: Error) -> String {
    let mut s = String::from("TLS: ");
    s.push_str(e.as_str());
    if let Error::Alert(code) = e {
        s.push_str(" (alert ");
        s.push_str(&util::u64_str(code as u64));
        s.push(')');
    }
    s
}

/// One-line summary: "TLSv1.3 TLS_AES_128_GCM_SHA256 x25519, cert CN=… (verified via …)".
pub fn summary(info: &SessionInfo) -> String {
    let mut s = String::from("TLSv1.3 ");
    s.push_str(info.suite);
    s.push(' ');
    s.push_str(info.group);
    s.push_str(", cert CN=");
    s.push_str(&String::from_utf8_lossy(&info.subject_cn));
    s.push_str(", issuer CN=");
    s.push_str(&String::from_utf8_lossy(&info.issuer_cn));
    if info.verified {
        s.push_str(", verified via ");
        s.push_str(info.root);
    } else {
        s.push_str(", NOT verified");
    }
    s
}
