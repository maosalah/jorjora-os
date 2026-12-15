//! Shared helpers for MikroOS Ring-3 coreutils.
//!
//! Included by each binary via `#[path = "../util.rs"] mod util;` alongside the
//! `sys` and `rt` modules. References the sibling `sys` module as `crate::sys`.

#![allow(dead_code)]

use alloc::string::String;
use alloc::vec::Vec;

use crate::sys;

// ── Output ───────────────────────────────────────────────────────────────────

pub fn out(s: &str) {
    sys::write(sys::STDOUT, s.as_bytes());
}

pub fn outb(b: &[u8]) {
    sys::write(sys::STDOUT, b);
}

pub fn outln(s: &str) {
    sys::write(sys::STDOUT, s.as_bytes());
    sys::write(sys::STDOUT, b"\r\n");
}

pub fn err(s: &str) {
    sys::write(sys::STDERR, s.as_bytes());
}

/// Print `prog: msg` to stderr followed by CRLF (standard coreutils error form).
pub fn errln2(prog: &str, msg: &str) {
    sys::write(sys::STDERR, prog.as_bytes());
    sys::write(sys::STDERR, b": ");
    sys::write(sys::STDERR, msg.as_bytes());
    sys::write(sys::STDERR, b"\r\n");
}

/// True when stdout is the terminal/console (not redirected to a file or pipe).
/// An un-redirected fd 1 has no fd-table entry, so `fstat` reports EBADF; a file
/// succeeds and a pipe reports ESPIPE.
pub fn stdout_is_tty() -> bool {
    let mut st = sys::Stat::zeroed();
    sys::fstat(sys::STDOUT, &mut st) == -9
}

// ── Paths & arguments ──────────────────────────────────────────────────────────

/// Build a NUL-terminated copy of `path` suitable for the path syscalls.
pub fn cstr(path: &[u8]) -> Vec<u8> {
    let mut v = Vec::with_capacity(path.len() + 1);
    v.extend_from_slice(path);
    v.push(0);
    v
}

/// Read argv entry `i` as a NUL-terminated byte slice, or None past the end.
pub fn arg(argv: *const *const u8, i: usize) -> Option<&'static [u8]> {
    unsafe {
        let p = *argv.add(i);
        if p.is_null() {
            return None;
        }
        let mut len = 0;
        while *p.add(len) != 0 {
            len += 1;
        }
        Some(core::slice::from_raw_parts(p, len))
    }
}

/// Collect argv[1..] (the real arguments, excluding the program name).
pub fn argv_rest(argc: usize, argv: *const *const u8) -> Vec<&'static [u8]> {
    let mut v = Vec::new();
    let mut i = 1;
    while i < argc {
        if let Some(a) = arg(argv, i) {
            v.push(a);
        }
        i += 1;
    }
    v
}

// ── File helpers ─────────────────────────────────────────────────────────────

/// Read an entire open descriptor into a Vec.
pub fn read_all(fd: i64) -> Vec<u8> {
    let mut data = Vec::new();
    let mut buf = [0u8; 4096];
    loop {
        let n = sys::read(fd, &mut buf);
        if n <= 0 {
            break;
        }
        data.extend_from_slice(&buf[..n as usize]);
    }
    data
}

/// Open + read + close a file (path is a raw, non-terminated byte slice).
/// Returns the contents, or Err with the negative open() error code.
pub fn read_file(path: &[u8]) -> Result<Vec<u8>, i64> {
    let p = cstr(path);
    let fd = sys::open(&p, sys::O_RDONLY, 0);
    if fd < 0 {
        return Err(fd);
    }
    let data = read_all(fd);
    sys::close(fd);
    Ok(data)
}

/// Format an unsigned integer into a heap String (no_std-friendly).
pub fn u64_str(mut n: u64) -> String {
    if n == 0 {
        return String::from("0");
    }
    let mut buf = [0u8; 20];
    let mut i = buf.len();
    while n > 0 {
        i -= 1;
        buf[i] = b'0' + (n % 10) as u8;
        n /= 10;
    }
    String::from(core::str::from_utf8(&buf[i..]).unwrap_or("0"))
}

/// Format a byte count as a short human-readable size: `0`..`1023` as-is, then
/// `K`/`M`/`G` with one decimal below 10 of a unit ("4.0K", "14K", "1.2M").
pub fn human_size(bytes: u64) -> String {
    const UNITS: [&str; 4] = ["", "K", "M", "G"];
    if bytes < 1024 {
        return u64_str(bytes);
    }
    let mut val = bytes;
    let mut unit = 0;
    // Keep the remainder for a single decimal place.
    let mut rem = 0u64;
    while val >= 1024 && unit < UNITS.len() - 1 {
        rem = val % 1024;
        val /= 1024;
        unit += 1;
    }
    let mut s = u64_str(val);
    if val < 10 {
        // One decimal digit (tenths), rounded down.
        let tenths = (rem * 10) / 1024;
        s.push('.');
        s.push_str(&u64_str(tenths));
    }
    s.push_str(UNITS[unit]);
    s
}

/// Resolve a uid to a display name. The kernel seeds `root` (0); other users are
/// shown numerically (there is no userland passwd lookup yet).
pub fn uid_name(uid: u32) -> String {
    match uid {
        0 => String::from("root"),
        _ => u64_str(uid as u64),
    }
}

/// Right-pad `s` with spaces to at least `w` display columns (left-justify).
pub fn pad_right(s: &str, w: usize) -> String {
    let mut out = String::from(s);
    for _ in s.len()..w {
        out.push(' ');
    }
    out
}

/// Left-pad `s` with spaces to at least `w` display columns (right-justify).
pub fn pad_left(s: &str, w: usize) -> String {
    let mut out = String::new();
    for _ in s.len()..w {
        out.push(' ');
    }
    out.push_str(s);
    out
}

// ── Network formatting ─────────────────────────────────────────────────────────

/// Format a 4-byte IPv4 address as dotted-quad ("10.0.2.15").
pub fn ip_str(ip: [u8; 4]) -> String {
    let mut s = String::new();
    for (i, b) in ip.iter().enumerate() {
        if i > 0 {
            s.push('.');
        }
        s.push_str(&u64_str(*b as u64));
    }
    s
}

/// Format a 6-byte MAC address as colon-separated lowercase hex.
pub fn mac_str(mac: [u8; 6]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut s = String::new();
    for (i, b) in mac.iter().enumerate() {
        if i > 0 {
            s.push(':');
        }
        s.push(HEX[(b >> 4) as usize] as char);
        s.push(HEX[(b & 0xf) as usize] as char);
    }
    s
}

/// Parse a dotted-quad string into 4 bytes. Returns None if malformed.
pub fn parse_ip(b: &[u8]) -> Option<[u8; 4]> {
    let mut out = [0u8; 4];
    let mut idx = 0;
    let mut cur: u32 = 0;
    let mut digits = 0;
    for &c in b {
        if c == b'.' {
            if digits == 0 || idx >= 3 {
                return None;
            }
            out[idx] = cur as u8;
            idx += 1;
            cur = 0;
            digits = 0;
        } else if (b'0'..=b'9').contains(&c) {
            cur = cur * 10 + (c - b'0') as u32;
            if cur > 255 {
                return None;
            }
            digits += 1;
        } else {
            return None;
        }
    }
    if idx != 3 || digits == 0 {
        return None;
    }
    out[3] = cur as u8;
    Some(out)
}

/// Format Unix seconds (UTC) as "YYYY-MM-DD HH:MM:SS". Returns "-" for 0.
pub fn unix_to_date(secs: u32) -> String {
    if secs == 0 {
        return String::from("-");
    }
    let is_leap = |y: u32| (y % 4 == 0 && y % 100 != 0) || y % 400 == 0;
    let mdays = [31u32, 28, 31, 30, 31, 30, 31, 31, 30, 31, 30, 31];
    let mut s = secs as u64;
    let sec = (s % 60) as u32;
    s /= 60;
    let min = (s % 60) as u32;
    s /= 60;
    let hour = (s % 24) as u32;
    let mut days = (s / 24) as u32;
    let mut year = 1970u32;
    loop {
        let dy = if is_leap(year) { 366 } else { 365 };
        if days >= dy { days -= dy; year += 1; } else { break; }
    }
    let mut month = 1u32;
    for m in 0..12 {
        let mut dm = mdays[m];
        if m == 1 && is_leap(year) { dm += 1; }
        if days >= dm { days -= dm; month += 1; } else { break; }
    }
    let day = days + 1;
    let two = |n: u32| -> String {
        let mut t = String::new();
        if n < 10 { t.push('0'); }
        t.push_str(&u64_str(n as u64));
        t
    };
    let mut out = u64_str(year as u64);
    out.push('-'); out.push_str(&two(month));
    out.push('-'); out.push_str(&two(day));
    out.push(' '); out.push_str(&two(hour));
    out.push(':'); out.push_str(&two(min));
    out.push(':'); out.push_str(&two(sec));
    out
}

// ── Base64 ────────────────────────────────────────────────────────────────────

const B64: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";

/// Standard base64 encode (with `=` padding).
pub fn base64_encode(data: &[u8]) -> String {
    let mut out = String::new();
    let mut i = 0;
    while i + 3 <= data.len() {
        let n = (data[i] as u32) << 16 | (data[i + 1] as u32) << 8 | data[i + 2] as u32;
        out.push(B64[(n >> 18 & 63) as usize] as char);
        out.push(B64[(n >> 12 & 63) as usize] as char);
        out.push(B64[(n >> 6 & 63) as usize] as char);
        out.push(B64[(n & 63) as usize] as char);
        i += 3;
    }
    match data.len() - i {
        1 => {
            let n = (data[i] as u32) << 16;
            out.push(B64[(n >> 18 & 63) as usize] as char);
            out.push(B64[(n >> 12 & 63) as usize] as char);
            out.push_str("==");
        }
        2 => {
            let n = (data[i] as u32) << 16 | (data[i + 1] as u32) << 8;
            out.push(B64[(n >> 18 & 63) as usize] as char);
            out.push(B64[(n >> 12 & 63) as usize] as char);
            out.push(B64[(n >> 6 & 63) as usize] as char);
            out.push('=');
        }
        _ => {}
    }
    out
}

/// Standard base64 decode. Ignores whitespace; returns None on invalid input.
pub fn base64_decode(s: &[u8]) -> Option<Vec<u8>> {
    let val = |c: u8| -> Option<u8> {
        match c {
            b'A'..=b'Z' => Some(c - b'A'),
            b'a'..=b'z' => Some(c - b'a' + 26),
            b'0'..=b'9' => Some(c - b'0' + 52),
            b'+' => Some(62),
            b'/' => Some(63),
            _ => None,
        }
    };
    let mut out = Vec::new();
    let mut acc = 0u32;
    let mut bits = 0u32;
    for &c in s {
        if c == b'=' || c == b'\n' || c == b'\r' || c == b' ' || c == b'\t' {
            continue;
        }
        let v = val(c)?;
        acc = (acc << 6) | v as u32;
        bits += 6;
        if bits >= 8 {
            bits -= 8;
            out.push((acc >> bits) as u8);
        }
    }
    Some(out)
}

/// Parse a leading non-negative integer from bytes (for flags like -n 5).
pub fn parse_usize(b: &[u8]) -> Option<usize> {
    if b.is_empty() {
        return None;
    }
    let mut n: usize = 0;
    for &c in b {
        if !(b'0'..=b'9').contains(&c) {
            return None;
        }
        n = n.checked_mul(10)?.checked_add((c - b'0') as usize)?;
    }
    Some(n)
}
