//! `threadtest` — exercise Ring-3 threads, futexes and the libmikro sync
//! primitives. Prints one line per check (stdout + kernel serial log) and a final
//! `threadtest: PASS` / `threadtest: FAIL (n)`; exit status = number of failures.
//!
//! Checks: create/join with results and exit codes, a futex-mutex-protected
//! counter hammered by 4 threads, per-thread FPU/SSE state across preemption,
//! per-thread TLS (FS base), Semaphore/Condvar producer–consumer, RwLock, Once,
//! futex timeout, and CPU affinity.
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
use core::sync::atomic::{AtomicU32, AtomicU64, Ordering};

use sys::sync::{current_tid, spawn, Condvar, Mutex, Once, RwLock, Semaphore};

const THREADS: usize = 4;
const ITERS: u64 = 20_000;

static FAILS: AtomicU32 = AtomicU32::new(0);

fn report(name: &str, ok: bool, detail: &str) {
    let mut line = String::from("threadtest: ");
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

fn n(v: u64) -> String {
    util::u64_str(v)
}

static COUNTER: Mutex<u64> = Mutex::new(0);
static RACY_SEEN_TIDS: Mutex<Vec<u64>> = Mutex::new(Vec::new());

fn mutex_counter() {
    let mut handles = Vec::new();
    for _ in 0..THREADS {
        match spawn(|| {
            let me = current_tid();
            for i in 0..ITERS {
                let mut g = COUNTER.lock();
                // Non-atomic read-modify-write with a window: only mutual
                // exclusion keeps the total exact.
                let v = *g;
                if i % 512 == 0 {
                    sys::r#yield();
                }
                *g = v + 1;
            }
            RACY_SEEN_TIDS.lock().push(me);
            me
        }) {
            Ok(h) => handles.push(h),
            Err(e) => {
                report("spawn", false, &n(e.unsigned_abs()));
                return;
            }
        }
    }
    let mut tids = Vec::new();
    for h in handles {
        let tid = h.tid();
        match h.join() {
            Ok(ret) => {
                if ret != tid {
                    report("join result", false, "closure result != tid");
                }
                tids.push(ret);
            }
            Err(e) => report("join", false, &n(e.unsigned_abs())),
        }
    }
    let total = *COUNTER.lock();
    let want = THREADS as u64 * ITERS;
    let mut d = String::from("counter=");
    d.push_str(&n(total));
    d.push_str(" expected=");
    d.push_str(&n(want));
    report("futex mutex counter (4 threads)", total == want, &d);
    tids.sort();
    tids.dedup();
    let pid = sys::getpid() as u64;
    report(
        "distinct tids, none == pid",
        tids.len() == THREADS && !tids.contains(&pid),
        "",
    );
}

fn fpu_state() {
    // Each thread accumulates a different f64 series; a lost/shared FPU context
    // across preemption would corrupt the partial sums.
    let mut hs = Vec::new();
    for k in 1..=THREADS as u64 {
        let h = spawn(move || {
            let step = k as f64 * 0.25;
            let mut acc = 0.0f64;
            let mut x = 0.0f64;
            for i in 0..200_000u64 {
                acc += x;
                x += step;
                if i % 20_000 == 0 {
                    sys::r#yield();
                }
            }
            // sum_{i<N} i*step = step * N(N-1)/2
            let nn = 200_000f64;
            let want = step * nn * (nn - 1.0) / 2.0;
            (acc - want).abs() < 1.0
        });
        match h {
            Ok(h) => hs.push(h),
            Err(_) => report("fpu spawn", false, ""),
        }
    }
    let mut all = true;
    for h in hs {
        all &= h.join().unwrap_or(false);
    }
    report("per-thread FPU/SSE state across preemption", all, "");
}

fn tls() {
    let main_ok = current_tid() == sys::gettid();
    let h = spawn(|| current_tid() == sys::gettid() && sys::gettid() != sys::getpid() as u64);
    let child_ok = h.map(|h| h.join().unwrap_or(false)).unwrap_or(false);
    report("TLS (FS base) holds each thread's tid", main_ok && child_ok, "");
    report("main thread tid == pid", sys::gettid() == sys::getpid() as u64, "");
}

static SEM_ITEMS: Semaphore = Semaphore::new(0);
static QUEUE: Mutex<Vec<u64>> = Mutex::new(Vec::new());
static NOT_EMPTY: Condvar = Condvar::new();
static CV_QUEUE: Mutex<Vec<u64>> = Mutex::new(Vec::new());

fn semaphore_condvar() {
    // Semaphore: producer posts 100 items, consumer (main) takes them all.
    let p = spawn(|| {
        for i in 0..100u64 {
            QUEUE.lock().push(i);
            SEM_ITEMS.release();
        }
    });
    let mut sum = 0u64;
    for _ in 0..100 {
        SEM_ITEMS.acquire();
        sum += QUEUE.lock().pop().unwrap_or(0);
    }
    if let Ok(p) = p {
        let _ = p.join();
    }
    report("semaphore producer/consumer", sum == 4950, &n(sum));

    // Condvar: consumer thread waits for items the main thread produces.
    let c = spawn(|| {
        let mut got = 0u64;
        let mut s = 0u64;
        while got < 50 {
            let mut g = NOT_EMPTY.wait_while(CV_QUEUE.lock(), |q| q.is_empty());
            while let Some(v) = g.pop() {
                s += v;
                got += 1;
            }
        }
        s
    });
    for i in 0..50u64 {
        CV_QUEUE.lock().push(i);
        NOT_EMPTY.notify_one();
        if i % 10 == 0 {
            sys::sleep(1);
        }
    }
    let s = c.map(|c| c.join().unwrap_or(0)).unwrap_or(0);
    report("condvar producer/consumer", s == 1225, &n(s));
}

static TABLE: RwLock<[u64; 8]> = RwLock::new([0; 8]);
static ONCE: Once = Once::new();
static ONCE_RUNS: AtomicU32 = AtomicU32::new(0);

fn rwlock_once() {
    let mut hs = Vec::new();
    for k in 0..THREADS as u64 {
        if let Ok(h) = spawn(move || {
            ONCE.call_once(|| {
                ONCE_RUNS.fetch_add(1, Ordering::SeqCst);
            });
            let mut bad = 0u64;
            for i in 0..2_000u64 {
                if (i + k) % 4 == 0 {
                    let mut w = TABLE.write();
                    let v = w[0] + 1;
                    for e in w.iter_mut() {
                        *e = v;
                    }
                } else {
                    let r = TABLE.read();
                    // A reader must never observe a half-written row.
                    if r.iter().any(|e| *e != r[0]) {
                        bad += 1;
                    }
                }
            }
            bad
        }) {
            hs.push(h);
        }
    }
    let mut bad = 0;
    for h in hs {
        bad += h.join().unwrap_or(1);
    }
    let writes = TABLE.read()[0];
    let mut d = String::from("writes=");
    d.push_str(&n(writes));
    report("rwlock consistency", bad == 0 && writes == 2_000, &d);
    report("once ran exactly once", ONCE_RUNS.load(Ordering::SeqCst) == 1, "");
}

static FUTEX_WORD: AtomicU32 = AtomicU32::new(5);

fn futex_timeout_and_raw() {
    let t0 = sys::gettime();
    let _ = t0;
    let r = sys::futex_wait(&FUTEX_WORD, 5, 50, 0);
    report("futex_wait timeout → ETIMEDOUT", r == -110, "");
    let r = sys::futex_wait(&FUTEX_WORD, 6, 0, 0);
    report("futex_wait value mismatch → EAGAIN", r == -11, "");
}

static RAW_STACK_TOP: AtomicU64 = AtomicU64::new(0);

extern "C" fn raw_entry(arg: u64) -> ! {
    sys::thread_exit(arg as i32)
}

fn raw_create_join() {
    let len = 16 * 1024u64;
    let base = sys::mmap_anon(len);
    if base < 0 {
        report("raw thread_create", false, "mmap failed");
        return;
    }
    let top = base as u64 + len;
    RAW_STACK_TOP.store(top, Ordering::SeqCst);
    let tid = sys::thread_create(raw_entry, top, 42);
    let code = if tid > 0 { sys::thread_join(tid as u64) } else { Err(tid) };
    report("raw thread_create/thread_exit(42)/join", code == Ok(42), "");
    report("join of already-joined tid → ESRCH", tid > 0 && sys::thread_join(tid as u64) == Err(-3), "");
    report("join self → EINVAL", sys::thread_join(sys::gettid()) == Err(-22), "");
    sys::munmap(base as u64, len);
}

fn affinity() {
    let r = sys::sched_setaffinity(0, 1);
    let got = sys::sched_getaffinity(0);
    report("sched_setaffinity(self, cpu0)", r == 0 && got == 1, "");
    // Spawned thread pinned to CPU0 still runs to completion.
    let h = spawn(|| {
        sys::sched_setaffinity(0, 1);
        let mut x = 0u64;
        for i in 0..10_000u64 {
            x = x.wrapping_add(i);
        }
        x
    });
    let ok = h.map(|h| h.join() == Ok(49_995_000)).unwrap_or(false);
    report("pinned thread completes", ok, "");
    let bad = sys::sched_setaffinity(0, 1u64 << 63);
    report("affinity to offline CPU → EINVAL", bad == -22, "");
    sys::sched_setaffinity(0, 0);
}

#[no_mangle]
pub extern "C" fn rust_main(_argc: usize, _argv: *const *const u8) -> i32 {
    util::outln("threadtest: starting");
    sys::debug(b"threadtest: starting");
    raw_create_join();
    tls();
    mutex_counter();
    fpu_state();
    semaphore_condvar();
    rwlock_once();
    futex_timeout_and_raw();
    affinity();
    let f = FAILS.load(Ordering::SeqCst);
    let mut line = String::from("threadtest: ");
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
