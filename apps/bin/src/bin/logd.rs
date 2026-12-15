//! `logd` — MikroOS Ring-3 log service.
//!
//! Drains the structured kernel log ring (`SYS_KLOG_READ`, the same source
//! `dmesg` reads, which keeps working unchanged) into `/var/log/kernel.log`
//! every 10 s, with size-based rotation:
//!
//!   kernel.log  →  kernel.log.1  →  kernel.log.2  →  kernel.log.3  (dropped)
//!
//! once `kernel.log` would exceed `MAX_LOG_BYTES` (3 rotated files are kept).
//!
//! Supervised by the kernel service manager (`kernel::serviced`, unit `logd`):
//! it calls `svc_ready()` once the log directory is usable and its first
//! batch is written, sends `svc_heartbeat()` every loop (watchdog = 60 s), and
//! on SIGTERM (shutdown) flushes what is left and exits 0.
//!
//! Each boot starts with a `--- logd: boot <unix-time> ---` marker. On a
//! restart within the same boot, lines up to the last timestamp already in
//! the file are skipped so the log is not duplicated.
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

use alloc::string::String;
use alloc::vec::Vec;

const LOG_DIR: &[u8] = b"/var/log";
const LOG: &str = "/var/log/kernel.log";
/// Rotate when kernel.log would grow past this.
const MAX_LOG_BYTES: u64 = 48 * 1024;
/// Rotated generations kept (kernel.log.1 .. kernel.log.KEEP).
const KEEP: u32 = 3;
/// Flush period, in 1-second polling steps.
const FLUSH_EVERY_S: u32 = 10;
const READ_BUF: usize = 64 * 1024;
const TICKS_PER_S: u64 = 100;

fn cpath(s: &str) -> Vec<u8> {
    util::cstr(s.as_bytes())
}

fn file_size(path: &str) -> Option<u64> {
    let mut st = sys::Stat::zeroed();
    if sys::stat(&cpath(path), &mut st) == 0 {
        Some(st.size)
    } else {
        None
    }
}

fn rotated(n: u32) -> String {
    alloc::format!("{}.{}", LOG, n)
}

/// kernel.log.(KEEP-1) → .KEEP … kernel.log → .1
fn rotate() {
    let _ = sys::unlink(&cpath(&rotated(KEEP)));
    let mut n = KEEP - 1;
    while n >= 1 {
        let _ = sys::rename(&cpath(&rotated(n)), &cpath(&rotated(n + 1)));
        n -= 1;
    }
    let _ = sys::rename(&cpath(LOG), &cpath(&rotated(1)));
}

fn append(data: &[u8]) -> bool {
    if data.is_empty() {
        return true;
    }
    if file_size(LOG).unwrap_or(0) + data.len() as u64 > MAX_LOG_BYTES {
        rotate();
    }
    let fd = sys::open(&cpath(LOG), sys::O_WRONLY | sys::O_CREAT | sys::O_APPEND, 0o640);
    if fd < 0 {
        return false;
    }
    let mut off = 0;
    while off < data.len() {
        let n = sys::write(fd, &data[off..]);
        if n <= 0 {
            break;
        }
        off += n as usize;
    }
    sys::close(fd);
    off == data.len()
}

/// `[      ms] ...` → ms.
fn line_ms(line: &[u8]) -> Option<u64> {
    let close = line.iter().position(|&b| b == b']')?;
    if line.first() != Some(&b'[') {
        return None;
    }
    let mut v = 0u64;
    let mut any = false;
    for &c in &line[1..close] {
        if c.is_ascii_digit() {
            v = v * 10 + (c - b'0') as u64;
            any = true;
        }
    }
    if any { Some(v) } else { None }
}

fn parse_u64(b: &[u8]) -> Option<u64> {
    let mut v = 0u64;
    let mut any = false;
    for &c in b {
        if !c.is_ascii_digit() {
            break;
        }
        v = v.checked_mul(10)?.checked_add((c - b'0') as u64)?;
        any = true;
    }
    if any { Some(v) } else { None }
}

/// If kernel.log already belongs to this boot (its last boot marker matches
/// `boot_time` ± 2 s), the newest kernel timestamp it contains.
fn resume_point(boot_time: u64) -> Option<u64> {
    let data = util::read_file(LOG.as_bytes()).ok()?;
    let marker = b"--- logd: boot ";
    let mut last_marker: Option<usize> = None;
    let mut i = 0;
    while i + marker.len() <= data.len() {
        if &data[i..i + marker.len()] == marker {
            last_marker = Some(i);
        }
        i += 1;
    }
    let m = last_marker?;
    let t = parse_u64(&data[m + marker.len()..])?;
    if t.abs_diff(boot_time) > 2 {
        return None;
    }
    data[m..]
        .split(|&b| b == b'\n')
        .filter_map(line_ms)
        .max()
}

#[no_mangle]
pub extern "C" fn rust_main(_argc: usize, _argv: *const *const u8) -> i32 {
    let _ = sys::mkdir(&util::cstr(b"/var"), 0o755);
    let _ = sys::mkdir(&util::cstr(LOG_DIR), 0o755);

    let uptime_s = sys::vdso_uptime_ms().max(0) as u64 / 1000;
    let boot_time = (sys::gettime().max(0) as u64).saturating_sub(uptime_s);
    let mut skip_until_ms = resume_point(boot_time);
    if skip_until_ms.is_none() {
        let marker = alloc::format!("--- logd: boot {} ---\n", boot_time);
        append(marker.as_bytes());
    }

    let mut buf: Vec<u8> = Vec::new();
    buf.resize(READ_BUF, 0);
    let mut since: u64 = 0;
    let mut ready = false;
    let mut tick: u32 = 0;
    let mut failures = 0u32;

    loop {
        let stopping = sys::sig_pending() & ((1 << sys::SIGTERM) | (1 << sys::SIGINT) | (1 << sys::SIGHUP)) != 0;
        if stopping || tick % FLUSH_EVERY_S == 0 {
            // Next sequence BEFORE reading: lines that arrive while we read are
            // left for the next round instead of being duplicated.
            let next = unsafe { sys::syscall3(sys::SYS_KLOG_READ, 0, 0, 0) };
            if next < 0 {
                util::errln2("logd", "klog_read refused (needs SYS_AUDIT)");
                return 1;
            }
            let next = next as u64;
            if next > since {
                let n = unsafe {
                    sys::syscall3(sys::SYS_KLOG_READ, buf.as_mut_ptr() as u64, READ_BUF as u64, since)
                };
                if n > 0 {
                    let want = (next - since) as usize;
                    let mut out: Vec<u8> = Vec::new();
                    for line in buf[..n as usize].split(|&b| b == b'\n').filter(|l| !l.is_empty()).take(want) {
                        if let (Some(skip), Some(ms)) = (skip_until_ms, line_ms(line)) {
                            if ms <= skip {
                                continue;
                            }
                        }
                        out.extend_from_slice(line);
                        out.push(b'\n');
                    }
                    skip_until_ms = None;
                    if append(&out) {
                        failures = 0;
                    } else {
                        failures += 1;
                        if failures == 3 {
                            util::errln2("logd", "cannot write /var/log/kernel.log");
                        }
                    }
                }
                since = next;
            }
            if !ready {
                sys::svc_ready();
                ready = true;
            }
        }
        if stopping {
            return 0;
        }
        sys::svc_heartbeat();
        sys::sleep(TICKS_PER_S);
        tick = tick.wrapping_add(1);
    }
}
