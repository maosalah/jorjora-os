//! `schedtest` — scheduler / timer / wait-queue self-test and SMP load generator.
//!
//! Checks (one line each, stdout + kernel serial log, then `schedtest: PASS` /
//! `schedtest: FAIL (n)`; exit status = number of failures):
//!
//! * `clock_ns` is monotonic and advances across a sleep.
//! * `nanosleep(2 ms)` really sleeps ~2 ms (timer heap + one-shot LAPIC + wake
//!   preemption), not a whole 10 ms tick (median of 21 samples).
//! * `setpriority` / `getpriority` round-trip; raising above Normal without
//!   `PROC_SCHED` is refused (EPERM) — or allowed for a privileged caller.
//! * Pipe read blocks on a wait queue and is woken by the writer.
//! * N CPU-bound threads (2 × online CPUs) all make progress for a fixed time
//!   window (no starvation, per-CPU queues + stealing spread them), including
//!   one at nice 19 (Low) competing with Normal ones — aging keeps it running.
//! * Per-CPU scheduler counters (`sched_stats`) before/after, printed.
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
use core::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};

use sys::sync::spawn;

static FAILS: AtomicU32 = AtomicU32::new(0);

fn n(v: u64) -> String {
    util::u64_str(v)
}

fn report(name: &str, ok: bool, detail: &str) {
    let mut line = String::from("schedtest: ");
    line.push_str(if ok { "ok   " } else { "FAIL " });
    line.push_str(name);
    if !detail.is_empty() {
        line.push_str(" — ");
        line.push_str(detail);
    }
    util::outln(&line);
    sys::debug(line.as_bytes());
    if !ok {
        FAILS.fetch_add(1, Ordering::SeqCst);
    }
}

fn info(s: &str) {
    let mut line = String::from("schedtest: ");
    line.push_str(s);
    util::outln(&line);
    sys::debug(line.as_bytes());
}

fn clock_ns() -> u64 {
    unsafe { sys::syscall3(sys::SYS_CLOCK_NS, 0, 0, 0) as u64 }
}

fn nanosleep(ns: u64) {
    unsafe {
        sys::syscall3(sys::SYS_NANOSLEEP, ns / 1_000_000_000, ns % 1_000_000_000, 0);
    }
}

fn setpriority(which: u64, who: u64, nice: i64) -> i64 {
    unsafe { sys::syscall3(sys::SYS_SETPRIORITY, which, who, nice as u64) }
}

fn getpriority(which: u64, who: u64) -> i64 {
    let r = unsafe { sys::syscall3(sys::SYS_GETPRIORITY, which, who, 0) };
    if r < 0 { r } else { 20 - r }
}

fn sched_stats() -> Vec<sys::SchedCpuStat> {
    let mut v = alloc::vec![sys::SchedCpuStat::default(); 16];
    let r = unsafe { sys::syscall3(sys::SYS_SCHED_STATS, v.as_mut_ptr() as u64, v.len() as u64, 0) };
    v.truncate(if r > 0 { r as usize } else { 0 });
    v
}

fn clock_and_sleep() {
    let a = clock_ns();
    let b = clock_ns();
    report("clock_ns monotonic", b >= a && a > 0, "");
    // 21 × 2 ms sleeps: median (robust to the odd scheduling delay on a loaded
    // system) must be ≥ 2 ms and well under a 10 ms tick.
    let mut samples: Vec<u64> = Vec::new();
    for _ in 0..21 {
        let t = clock_ns();
        nanosleep(2_000_000);
        samples.push((clock_ns() - t) / 1000);
    }
    samples.sort();
    let med = samples[samples.len() / 2];
    let mut d = String::from("median ");
    d.push_str(&n(med));
    d.push_str(" us, min ");
    d.push_str(&n(samples[0]));
    d.push_str(" us, max ");
    d.push_str(&n(samples[samples.len() - 1]));
    d.push_str(" us per 2 ms sleep");
    report("nanosleep(2ms) precision", samples[0] >= 1900 && med < 8000, &d);
}

fn priorities() {
    let r = setpriority(sys::PRIO_THREAD, 0, 5);
    let g = getpriority(sys::PRIO_THREAD, 0);
    report("setpriority(thread, nice 5) / getpriority", r == 0 && g == 5, "");
    let r = setpriority(sys::PRIO_PROCESS, 0, 10);
    let g = getpriority(sys::PRIO_PROCESS, 0);
    report("setpriority(process, nice 10) / getpriority", r == 0 && g == 10, "");
    let r = setpriority(sys::PRIO_THREAD, 0, -5);
    let mut d = String::from("rc=");
    if r < 0 {
        d.push('-');
    }
    d.push_str(&n(r.unsigned_abs()));
    // Either refused (unprivileged) or applied (PROC_SCHED holder).
    let g = getpriority(sys::PRIO_THREAD, 0);
    report(
        "nice -5 needs PROC_SCHED (EPERM) or applies",
        (r == -1 && g == 10) || (r == 0 && g == -5),
        &d,
    );
    report("setpriority bad which → EINVAL", setpriority(7, 0, 0) == -22, "");
    report("setpriority foreign tid → ESRCH", setpriority(sys::PRIO_THREAD, 1, 0) == -3, "");
    setpriority(sys::PRIO_PROCESS, 0, 0);
}

fn pipe_blocking() {
    let mut fds = [0i32; 2];
    if sys::pipe(&mut fds) != 0 {
        report("pipe", false, "pipe() failed");
        return;
    }
    let (rfd, wfd) = (fds[0] as i64, fds[1] as i64);
    let h = spawn(move || {
        let t0 = clock_ns();
        let mut buf = [0u8; 8];
        let r = sys::read(rfd, &mut buf);
        (r, clock_ns() - t0, buf[0])
    });
    nanosleep(50_000_000);
    sys::write(wfd, b"Z");
    match h.map(|h| h.join()) {
        Ok(Ok((r, waited, b))) => {
            let mut d = String::from("reader blocked ");
            d.push_str(&n(waited / 1_000_000));
            d.push_str(" ms");
            report("pipe read blocks until write", r == 1 && b == b'Z' && waited >= 40_000_000, &d);
        }
        _ => report("pipe read blocks until write", false, "thread failed"),
    }
    sys::close(rfd);
    sys::close(wfd);
}

static GO: AtomicBool = AtomicBool::new(false);
static STOP: AtomicBool = AtomicBool::new(false);

fn cpu_bound(window_ms: u64) {
    let before = sched_stats();
    let ncpu = before.len().max(1);
    let nthreads = (ncpu * 2).min(16);
    let counts: Vec<&'static AtomicU64> =
        (0..nthreads).map(|_| &*alloc::boxed::Box::leak(alloc::boxed::Box::new(AtomicU64::new(0)))).collect();
    let mut hs = Vec::new();
    for (i, c) in counts.iter().enumerate() {
        let c: &'static AtomicU64 = c;
        let low = i == 0;
        hs.push(spawn(move || {
            if low {
                // The Low-priority competitor: aging must still give it CPU.
                setpriority(sys::PRIO_THREAD, 0, 19);
            }
            while !GO.load(Ordering::Acquire) {
                sys::r#yield();
            }
            let mut x = 1u64;
            while !STOP.load(Ordering::Relaxed) {
                for _ in 0..2000 {
                    x = x.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
                }
                c.fetch_add(1, Ordering::Relaxed);
            }
            x
        }));
    }
    GO.store(true, Ordering::Release);
    nanosleep(window_ms * 1_000_000);
    STOP.store(true, Ordering::Release);
    let mut ok_join = true;
    for h in hs {
        match h {
            Ok(h) => ok_join &= h.join().is_ok(),
            Err(_) => ok_join = false,
        }
    }
    let after = sched_stats();
    let vals: Vec<u64> = counts.iter().map(|c| c.load(Ordering::Relaxed)).collect();
    let min = *vals.iter().min().unwrap_or(&0);
    let max = *vals.iter().max().unwrap_or(&0);
    let mut d = String::from("threads=");
    d.push_str(&n(nthreads as u64));
    d.push_str(" min=");
    d.push_str(&n(min));
    d.push_str(" max=");
    d.push_str(&n(max));
    d.push_str(" low-prio=");
    d.push_str(&n(vals[0]));
    report("all CPU-bound threads progress", ok_join && min > 0, &d);
    report("nice 19 thread not starved (aging)", vals[0] > 0, "");
    // Per-CPU distribution during the window.
    let mut line = String::from("per-cpu dispatches/steals/pulls/migrations/aged during load:");
    let mut busy_cpus = 0;
    for a in &after {
        let b = before.iter().find(|b| b.cpu == a.cpu).copied().unwrap_or_default();
        let dd = a.dispatches - b.dispatches;
        if dd > 0 {
            busy_cpus += 1;
        }
        line.push_str(" c");
        line.push_str(&n(a.cpu));
        line.push('=');
        line.push_str(&n(dd));
        line.push('/');
        line.push_str(&n(a.steals - b.steals));
        line.push('/');
        line.push_str(&n(a.balance_pulls - b.balance_pulls));
        line.push('/');
        line.push_str(&n(a.migrations - b.migrations));
        line.push('/');
        line.push_str(&n(a.aged_picks - b.aged_picks));
    }
    info(&line);
    let mut d = String::from("cpus used=");
    d.push_str(&n(busy_cpus as u64));
    d.push_str("/");
    d.push_str(&n(after.len() as u64));
    report("load spread over every online CPU", busy_cpus == after.len(), &d);
}

#[no_mangle]
pub extern "C" fn rust_main(argc: usize, argv: *const *const u8) -> i32 {
    // Optional arg: CPU-bound window in ms (default 3000).
    let window = util::arg(argv, 1)
        .and_then(|a| core::str::from_utf8(a).ok())
        .and_then(|s| s.parse::<u64>().ok())
        .filter(|_| argc > 1)
        .unwrap_or(3000);
    info("starting");
    clock_and_sleep();
    priorities();
    pipe_blocking();
    cpu_bound(window);
    let f = FAILS.load(Ordering::SeqCst);
    let mut line = String::from("schedtest: ");
    if f == 0 {
        line.push_str("PASS");
    } else {
        line.push_str("FAIL (");
        line.push_str(&n(f as u64));
        line.push(')');
    }
    util::outln(&line);
    sys::debug(line.as_bytes());
    f as i32
}
