//! Minimal HTTP/1.0 client shared by `curl` and `wget`.
//!
//! Included by each binary via `#[path = "../http.rs"] mod http;` alongside the
//! `sys`, `rt` and `util` modules — so it references the siblings as
//! `crate::sys` / `crate::util`.
//!
//! `http://` and `https://`. HTTPS runs over the `mikro-tls` TLS 1.3 client
//! (see `../tls.rs`, which every including binary must also declare as
//! `mod tls;`): certificate chain + host name + validity are verified against
//! the embedded root store unless `set_insecure(true)` was called (`-k`).
//! Requests are sent as HTTP/1.0 with `Connection: close`, so the server closes
//! the connection when the body is complete and we never have to deal with
//! chunked transfer-encoding.

#![allow(dead_code)]

use alloc::string::String;
use alloc::vec;
use alloc::vec::Vec;

use core::sync::atomic::{AtomicBool, Ordering};

use crate::sys;
use crate::tls;
use crate::util;

static INSECURE: AtomicBool = AtomicBool::new(false);

/// Skip certificate verification for https:// (curl -k / wget
/// --no-check-certificate).
pub fn set_insecure(on: bool) {
    INSECURE.store(on, Ordering::Relaxed);
}

/// One-line description of the most recent TLS session (for `-v`).
static mut LAST_TLS: Option<String> = None;

pub fn last_tls_summary() -> Option<String> {
    // Single-threaded process: no concurrent access.
    unsafe { (*core::ptr::addr_of!(LAST_TLS)).clone() }
}

/// Cap on a single response body so a runaway server can't exhaust the bump heap.
const MAX_BODY: usize = 256 * 1024;

#[derive(Clone)]
pub struct Url {
    pub https: bool,
    pub host: Vec<u8>,
    pub port: u16,
    pub path: Vec<u8>,
}

/// Parse `http://host[:port]/path` (scheme optional, defaults to http).
pub fn parse_url(raw: &[u8]) -> Option<Url> {
    let (https, rest): (bool, &[u8]) = if let Some(r) = strip_prefix(raw, b"http://") {
        (false, r)
    } else if let Some(r) = strip_prefix(raw, b"https://") {
        (true, r)
    } else if find(raw, b"://").is_some() {
        return None; // some other scheme we don't speak
    } else {
        (false, raw)
    };

    // Split host[:port] from the path at the first '/'.
    let (hostport, path): (&[u8], Vec<u8>) = match rest.iter().position(|&c| c == b'/') {
        Some(p) => (&rest[..p], rest[p..].to_vec()),
        None => (rest, b"/".to_vec()),
    };
    if hostport.is_empty() {
        return None;
    }

    let (host, port) = match hostport.iter().position(|&c| c == b':') {
        Some(p) => {
            let port = util::parse_usize(&hostport[p + 1..])? as u16;
            (hostport[..p].to_vec(), port)
        }
        None => (hostport.to_vec(), if https { 443 } else { 80 }),
    };

    Some(Url { https, host, port, path })
}

/// Re-serialise a Url for display / Location resolution.
pub fn url_to_string(u: &Url) -> String {
    let mut s = String::new();
    s.push_str(if u.https { "https://" } else { "http://" });
    s.push_str(&String::from_utf8_lossy(&u.host));
    let default = if u.https { 443 } else { 80 };
    if u.port != default {
        s.push(':');
        s.push_str(&util::u64_str(u.port as u64));
    }
    s.push_str(&String::from_utf8_lossy(&u.path));
    s
}

pub struct Response {
    pub status: u16,
    pub reason: Vec<u8>,
    pub headers: Vec<(Vec<u8>, Vec<u8>)>,
    pub body: Vec<u8>,
    pub raw_headers: Vec<u8>,
}

impl Response {
    /// Case-insensitive header lookup.
    pub fn header(&self, name: &[u8]) -> Option<&[u8]> {
        self.headers
            .iter()
            .find(|(k, _)| eq_ascii_ci(k, name))
            .map(|(_, v)| v.as_slice())
    }

    pub fn is_redirect(&self) -> bool {
        matches!(self.status, 301 | 302 | 303 | 307 | 308)
    }
}

#[derive(Clone, Copy, PartialEq)]
pub enum Method {
    Get,
    Head,
    Post,
}

pub struct Request<'a> {
    pub method: Method,
    pub url: Url,
    /// Extra header lines (without trailing CRLF), e.g. `Authorization: Basic ...`.
    pub headers: Vec<Vec<u8>>,
    pub body: Option<&'a [u8]>,
}

pub enum HttpError {
    Tls(tls::Error),
    Resolve,
    Socket,
    Connect(i64),
    Send,
    Recv(i64),
    Empty,
    BadResponse,
    TooLarge,
}

impl HttpError {
    pub fn message(&self) -> String {
        match self {
            HttpError::Tls(e) => tls::error_message(*e),
            HttpError::Resolve => String::from("could not resolve host"),
            HttpError::Socket => String::from("socket() failed"),
            HttpError::Connect(e) => {
                let mut s = String::from("connect() failed (errno ");
                s.push_str(&util::u64_str((-*e) as u64));
                s.push(')');
                s
            }
            HttpError::Send => String::from("send() failed"),
            HttpError::Recv(e) => {
                if *e == -11 {
                    String::from("receive timed out")
                } else {
                    let mut s = String::from("recv() error (errno ");
                    s.push_str(&util::u64_str((-*e) as u64));
                    s.push(')');
                    s
                }
            }
            HttpError::Empty => String::from("empty response from server"),
            HttpError::BadResponse => String::from("malformed HTTP response"),
            HttpError::TooLarge => String::from("response too large"),
        }
    }
}

/// Perform one request (no redirect following). The resolved IP is reported via
/// `on_connect` so the caller can print a curl/wget-style progress line.
pub fn request(req: &Request, on_connect: impl FnOnce([u8; 4], u16)) -> Result<Response, HttpError> {
    let host_c = util::cstr(&req.url.host);
    let ip = sys::net_resolve(&host_c).ok_or(HttpError::Resolve)?;
    on_connect(ip, req.url.port);

    let fd = sys::socket(sys::AF_INET, sys::SOCK_STREAM, 0);
    if fd < 0 {
        return Err(HttpError::Socket);
    }
    let rc = sys::connect(fd, ip, req.url.port);
    if rc < 0 {
        sys::close(fd);
        return Err(HttpError::Connect(rc));
    }

    let wire = build_request(req);
    let result = if req.url.https {
        exchange_tls(fd, &req.url.host, &wire)
    } else {
        exchange_plain(fd, &wire)
    };
    sys::close(fd);
    parse_response(result?, req.method == Method::Head)
}

/// Pre-size the response buffer so the bump allocator does not leak a chain
/// of doubling reallocations.
fn response_buffer() -> Vec<u8> {
    Vec::with_capacity(64 * 1024)
}

fn exchange_plain(fd: i64, wire: &[u8]) -> Result<Vec<u8>, HttpError> {
    if sys::send(fd, wire) < 0 {
        return Err(HttpError::Send);
    }
    // Drain until the peer closes (recv == 0). HTTP/1.0 + Connection: close means
    // EOF delimits the body.
    let mut raw = response_buffer();
    let mut buf = vec![0u8; 4096];
    loop {
        let n = sys::recv(fd, &mut buf);
        if n == 0 {
            break;
        }
        if n < 0 {
            return Err(HttpError::Recv(n));
        }
        if raw.len() + n as usize > MAX_BODY + 16 * 1024 {
            return Err(HttpError::TooLarge);
        }
        raw.extend_from_slice(&buf[..n as usize]);
    }
    Ok(raw)
}

fn exchange_tls(fd: i64, host: &[u8], wire: &[u8]) -> Result<Vec<u8>, HttpError> {
    let host = core::str::from_utf8(host).map_err(|_| HttpError::Resolve)?;
    let verify = !INSECURE.load(Ordering::Relaxed);
    let mut conn = tls::connect(fd, host, verify).map_err(HttpError::Tls)?;
    let mut summary = tls::summary(conn.info());
    if verify && !tls::clock_ok() {
        summary.push_str(" (clock unset: validity dates NOT checked)");
    }
    unsafe { *core::ptr::addr_of_mut!(LAST_TLS) = Some(summary) };
    conn.write(wire).map_err(HttpError::Tls)?;
    let mut raw = response_buffer();
    let mut buf = vec![0u8; 4096];
    loop {
        let n = conn.read(&mut buf).map_err(HttpError::Tls)?;
        if n == 0 {
            break;
        }
        if raw.len() + n > MAX_BODY + 16 * 1024 {
            return Err(HttpError::TooLarge);
        }
        raw.extend_from_slice(&buf[..n]);
    }
    conn.close();
    Ok(raw)
}

/// Perform a request, following up to `max_redirects` 3xx `Location` hops.
pub fn request_follow(
    req: Request,
    max_redirects: u32,
    mut on_connect: impl FnMut([u8; 4], u16, &Url),
) -> Result<Response, HttpError> {
    let mut cur = req.url.clone();
    let mut hops = 0u32;
    loop {
        let url_for_cb = cur.clone();
        let this = Request {
            method: req.method,
            url: cur.clone(),
            headers: req.headers.clone(),
            body: req.body,
        };
        let resp = request(&this, |ip, port| on_connect(ip, port, &url_for_cb))?;
        if hops < max_redirects && resp.is_redirect() {
            if let Some(loc) = resp.header(b"location") {
                if let Some(next) = resolve_location(&cur, loc) {
                    cur = next;
                    hops += 1;
                    continue;
                }
            }
        }
        return Ok(resp);
    }
}

fn build_request(req: &Request) -> Vec<u8> {
    let mut out: Vec<u8> = Vec::new();
    out.extend_from_slice(match req.method {
        Method::Get => b"GET ",
        Method::Head => b"HEAD ",
        Method::Post => b"POST ",
    });
    out.extend_from_slice(&req.url.path);
    out.extend_from_slice(b" HTTP/1.0\r\nHost: ");
    out.extend_from_slice(&req.url.host);
    out.extend_from_slice(b"\r\nUser-Agent: mikro-curl/1.0\r\nAccept: */*\r\nConnection: close\r\n");
    for h in &req.headers {
        out.extend_from_slice(h);
        out.extend_from_slice(b"\r\n");
    }
    if let Some(body) = req.body {
        out.extend_from_slice(b"Content-Length: ");
        out.extend_from_slice(util::u64_str(body.len() as u64).as_bytes());
        out.extend_from_slice(b"\r\n");
    }
    out.extend_from_slice(b"\r\n");
    if let Some(body) = req.body {
        out.extend_from_slice(body);
    }
    out
}

fn parse_response(raw: Vec<u8>, head_only: bool) -> Result<Response, HttpError> {
    if raw.is_empty() {
        return Err(HttpError::Empty);
    }
    let split = find(&raw, b"\r\n\r\n");
    let (head_end, body_start) = match split {
        Some(p) => (p, p + 4),
        None => (raw.len(), raw.len()),
    };
    let head = &raw[..head_end];
    let mut lines = head.split(|&c| c == b'\n').map(|l| trim_cr(l));

    let status_line = lines.next().ok_or(HttpError::BadResponse)?;
    // "HTTP/1.1 200 OK"
    let mut parts = status_line.splitn(3, |&c| c == b' ');
    let _ver = parts.next();
    let status = parts
        .next()
        .and_then(|s| util::parse_usize(s))
        .ok_or(HttpError::BadResponse)? as u16;
    let reason = parts.next().unwrap_or(b"").to_vec();

    let mut headers: Vec<(Vec<u8>, Vec<u8>)> = Vec::new();
    for line in lines {
        if line.is_empty() {
            continue;
        }
        if let Some(p) = line.iter().position(|&c| c == b':') {
            let key = line[..p].to_vec();
            let val = trim_sp(&line[p + 1..]).to_vec();
            headers.push((key, val));
        }
    }

    let body = if head_only {
        Vec::new()
    } else {
        raw[body_start..].to_vec()
    };

    Ok(Response {
        status,
        reason,
        headers,
        body,
        raw_headers: head.to_vec(),
    })
}

/// Resolve a (possibly relative) `Location` against the current URL.
fn resolve_location(base: &Url, loc: &[u8]) -> Option<Url> {
    if find(loc, b"://").is_some() {
        return parse_url(loc);
    }
    if loc.first() == Some(&b'/') {
        return Some(Url {
            https: base.https,
            host: base.host.clone(),
            port: base.port,
            path: loc.to_vec(),
        });
    }
    // Relative to the directory of the current path.
    let mut path = base.path.clone();
    let dir_end = path.iter().rposition(|&c| c == b'/').map(|p| p + 1).unwrap_or(0);
    path.truncate(dir_end);
    path.extend_from_slice(loc);
    Some(Url {
        https: base.https,
        host: base.host.clone(),
        port: base.port,
        path,
    })
}

// ── Small byte-slice helpers (no std) ────────────────────────────────────────

fn strip_prefix<'a>(s: &'a [u8], prefix: &[u8]) -> Option<&'a [u8]> {
    if s.len() >= prefix.len() && eq_ascii_ci(&s[..prefix.len()], prefix) {
        Some(&s[prefix.len()..])
    } else {
        None
    }
}

pub fn find(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    if needle.is_empty() || needle.len() > haystack.len() {
        return None;
    }
    (0..=haystack.len() - needle.len()).find(|&i| &haystack[i..i + needle.len()] == needle)
}

fn trim_cr(l: &[u8]) -> &[u8] {
    if l.last() == Some(&b'\r') {
        &l[..l.len() - 1]
    } else {
        l
    }
}

fn trim_sp(l: &[u8]) -> &[u8] {
    let mut s = 0;
    let mut e = l.len();
    while s < e && (l[s] == b' ' || l[s] == b'\t') {
        s += 1;
    }
    while e > s && (l[e - 1] == b' ' || l[e - 1] == b'\t') {
        e -= 1;
    }
    &l[s..e]
}

pub fn eq_ascii_ci(a: &[u8], b: &[u8]) -> bool {
    a.len() == b.len()
        && a.iter()
            .zip(b.iter())
            .all(|(x, y)| x.eq_ignore_ascii_case(y))
}
