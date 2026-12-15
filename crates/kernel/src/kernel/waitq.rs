//! Generic kernel wait queues: block a task until an event (or a timeout).
//!
//! MikroOS has no per-task kernel stacks: a syscall that cannot complete takes
//! its task off the CPU and the task later re-enters user mode through its
//! saved context. Before this module every such syscall used `SYS_RETRY`:
//! sleep one tick, re-run, re-check — i.e. polling at 100 Hz per waiter. A
//! wait queue instead parks the task (`ProcessState::Blocked`) until an event
//! source wakes it (or its deadline passes), so a blocked task costs nothing.
//!
//! Queues are named by a [`WaitKey`] (an object identity: a futex word, a
//! thread, a parent process, a pipe) and live in one table, so no object needs
//! to embed or own a queue and a dying object can't strand waiters.
//!
//! ## Protocol (lost-wakeup free)
//!
//! 1. [`prepare`]`(tid, key)` — queue the task BEFORE checking the condition
//!    (for pipes: while holding the pipe lock the waker also takes).
//! 2. Check the condition. If it already holds: [`cancel`] and finish.
//! 3. Otherwise block, in one of two styles:
//!    * **restart**: the handler returns `SYS_BLOCK`; the syscall gate rewinds
//!      the user RIP and calls [`commit`]. On wake the syscall re-executes and
//!      finds the condition true (`thread_join`, `wait`, pipe read/write).
//!    * **commit-return**: the handler stores its result in the saved context
//!      (`commit_return`) and calls [`commit`] itself with an optional deadline
//!      and the value a timeout should return instead (`futex_wait`,
//!      `nanosleep`).
//!
//! [`commit`] and every wake run under the `SCHEDULER` lock, so they are
//! serialised: a wake that dequeued the task before it committed leaves a
//! `woken` mark and `commit` returns false (the caller just re-runs/returns);
//! a wake after the commit makes the Blocked task runnable.
//!
//! Lock order: `SCHEDULER` → (`PROCESS_MANAGER`) → `WAITQ`; the table lock is a
//! leaf (nothing is locked while it is held). A waker that already holds
//! `SCHEDULER` uses [`wake_locked`]; [`wake`] detects a caller holding it on
//! this CPU (e.g. a pipe end dropped during process teardown) and defers the
//! wake to the next scheduler tick instead of self-deadlocking.

use alloc::collections::{BTreeMap, VecDeque};
use alloc::vec::Vec;
use core::sync::atomic::{AtomicU64, Ordering};

use super::scheduler::{ProcessId, Scheduler, SCHEDULER};
use super::spinlock::TrackedMutex;

/// Identity of a wait queue.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct WaitKey {
    kind: u8,
    a: u64,
    b: u64,
}

impl WaitKey {
    /// Private futex: (address-space key, user VA).
    pub const fn futex(as_key: u64, va: u64) -> Self {
        WaitKey { kind: 1, a: as_key, b: va }
    }
    /// `thread_join(tid)` waiters.
    pub const fn join(tid: ProcessId) -> Self {
        WaitKey { kind: 2, a: tid, b: 0 }
    }
    /// `wait()` callers of process `pid` (woken when one of its children exits).
    pub const fn child(pid: ProcessId) -> Self {
        WaitKey { kind: 3, a: pid, b: 0 }
    }
    /// Readers waiting for data in the pipe at `id`.
    pub const fn pipe_data(id: u64) -> Self {
        WaitKey { kind: 4, a: id, b: 0 }
    }
    /// Writers waiting for space in the pipe at `id`.
    pub const fn pipe_space(id: u64) -> Self {
        WaitKey { kind: 5, a: id, b: 0 }
    }
    /// A private queue nobody wakes (pure timed sleep).
    pub const fn sleep(tid: ProcessId) -> Self {
        WaitKey { kind: 6, a: tid, b: 0 }
    }
    /// Generic key for other subsystems: `(kind >= 16, a, b)`.
    pub const fn custom(kind: u8, a: u64, b: u64) -> Self {
        WaitKey { kind, a, b }
    }
}

struct TaskWait {
    key: WaitKey,
    seq: u64,
    /// Dequeued by a wake (or timed out) before it committed.
    woken: bool,
    /// Committed: the task is Blocked and must be made runnable by the waker.
    blocked: bool,
    /// Value written to the task's saved RAX on timeout (commit-return style).
    timeout_rax: Option<i64>,
}

struct Table {
    queues: BTreeMap<WaitKey, VecDeque<ProcessId>>,
    tasks: BTreeMap<ProcessId, TaskWait>,
    deferred: Vec<WaitKey>,
    next_seq: u64,
}

impl Table {
    const fn new() -> Self {
        Table { queues: BTreeMap::new(), tasks: BTreeMap::new(), deferred: Vec::new(), next_seq: 1 }
    }

    fn unqueue(&mut self, tid: ProcessId, key: WaitKey) {
        if let Some(q) = self.queues.get_mut(&key) {
            q.retain(|t| *t != tid);
            if q.is_empty() {
                self.queues.remove(&key);
            }
        }
    }

    fn remove_task(&mut self, tid: ProcessId) {
        if let Some(w) = self.tasks.remove(&tid) {
            self.unqueue(tid, w.key);
        }
    }
}

static WAITQ: TrackedMutex<Table> = TrackedMutex::new("WAITQ", true, Table::new());

static BLOCKS: AtomicU64 = AtomicU64::new(0);
static WAKES: AtomicU64 = AtomicU64::new(0);
static TIMEOUTS: AtomicU64 = AtomicU64::new(0);
static EARLY_WAKES: AtomicU64 = AtomicU64::new(0);

#[inline]
fn with_table<R>(f: impl FnOnce(&mut Table) -> R) -> R {
    x86_64::instructions::interrupts::without_interrupts(|| f(&mut WAITQ.lock()))
}

/// Step 1: queue task `tid` on `key` (replacing any previous registration).
pub fn prepare(tid: ProcessId, key: WaitKey) {
    with_table(|t| {
        t.remove_task(tid);
        let seq = t.next_seq;
        t.next_seq += 1;
        t.tasks.insert(tid, TaskWait { key, seq, woken: false, blocked: false, timeout_rax: None });
        t.queues.entry(key).or_insert_with(VecDeque::new).push_back(tid);
    });
}

/// The condition already holds (or the call failed): leave the queue.
pub fn cancel(tid: ProcessId) {
    with_table(|t| t.remove_task(tid));
}

/// Drop every trace of a task that is exiting / being killed. Safe under the
/// SCHEDULER lock.
pub fn forget(tid: ProcessId) {
    with_table(|t| t.remove_task(tid));
}

/// Step 3: block the calling task `tid` (running on this CPU) until woken, or
/// until `deadline_ns` ([`crate::kernel::timer::now_ns`] clock) when given —
/// on timeout its saved RAX becomes `timeout_rax` (if given) and it is made
/// runnable. Returns false — without blocking — when a wake already dequeued
/// it (the caller simply proceeds / re-runs). The caller must not hold the
/// SCHEDULER lock; on true it must hand the CPU on (`schedule()` + dispatch).
pub fn commit(tid: ProcessId, deadline_ns: Option<u64>, timeout_rax: Option<i64>) -> bool {
    let res = x86_64::instructions::interrupts::without_interrupts(|| {
        let mut s = SCHEDULER.lock();
        let r = with_table(|t| match t.tasks.get_mut(&tid) {
            Some(w) if !w.woken => {
                w.blocked = true;
                w.timeout_rax = timeout_rax;
                Some(w.seq)
            }
            _ => {
                t.remove_task(tid);
                None
            }
        });
        if r.is_some() {
            s.block_task(tid);
        }
        r
    });
    match res {
        Some(seq) => {
            BLOCKS.fetch_add(1, Ordering::Relaxed);
            if let Some(d) = deadline_ns {
                crate::kernel::timer::add(d, crate::kernel::timer::TimerAction::WaitTimeout { tid, seq });
            }
            true
        }
        None => {
            EARLY_WAKES.fetch_add(1, Ordering::Relaxed);
            false
        }
    }
}

/// Wake up to `n` waiters of `key` with the SCHEDULER lock already held.
/// Returns how many waiters were dequeued (blocked or not yet committed).
pub fn wake_locked(sched: &mut Scheduler, key: WaitKey, n: usize) -> usize {
    let mut runnable: Vec<ProcessId> = Vec::new();
    let count = with_table(|t| {
        let mut count = 0;
        while count < n {
            let tid = match t.queues.get_mut(&key).and_then(|q| q.pop_front()) {
                Some(x) => x,
                None => break,
            };
            match t.tasks.get_mut(&tid) {
                Some(w) if w.key == key => {
                    if w.blocked {
                        t.tasks.remove(&tid);
                        runnable.push(tid);
                    } else {
                        w.woken = true; // its commit will see this and not block
                    }
                    count += 1;
                }
                _ => {} // stale entry
            }
        }
        if t.queues.get(&key).map_or(false, |q| q.is_empty()) {
            t.queues.remove(&key);
        }
        count
    });
    for tid in runnable {
        WAKES.fetch_add(1, Ordering::Relaxed);
        sched.wake_process(tid);
    }
    count
}

/// Wake up to `n` waiters of `key`. Callable from any context that does not
/// hold `PROCESS_MANAGER`; if THIS CPU holds `SCHEDULER` the wake is deferred
/// to the next scheduler tick (≤ 10 ms) instead of deadlocking.
pub fn wake(key: WaitKey, n: usize) -> usize {
    // Fast path: nobody waits on `key` (the common case for pipe I/O) — don't
    // touch the scheduler lock at all.
    if !with_table(|t| t.queues.contains_key(&key)) {
        return 0;
    }
    if SCHEDULER.held_by_this_cpu() {
        with_table(|t| {
            if !t.deferred.contains(&key) {
                t.deferred.push(key);
            }
        });
        return 0;
    }
    x86_64::instructions::interrupts::without_interrupts(|| wake_locked(&mut SCHEDULER.lock(), key, n))
}

/// Queue a wake of everyone on `key` for the next scheduler tick (≤ 10 ms).
/// For contexts whose lock state is unknown (e.g. `Drop` impls that may run
/// during process teardown under other kernel locks).
pub fn wake_deferred(key: WaitKey) {
    with_table(|t| {
        if !t.deferred.contains(&key) {
            t.deferred.push(key);
        }
    });
}

/// Wake everyone on `key`.
pub fn wake_all(key: WaitKey) -> usize {
    wake(key, usize::MAX)
}

/// Run deferred wakes (scheduler tick, SCHEDULER held).
pub fn drain_deferred(sched: &mut Scheduler) {
    let keys = with_table(|t| {
        if t.deferred.is_empty() {
            Vec::new()
        } else {
            core::mem::take(&mut t.deferred)
        }
    });
    for k in keys {
        wake_locked(sched, k, usize::MAX);
    }
}

/// Timer-heap callback: wait number `seq` of task `tid` timed out.
pub fn on_timeout(tid: ProcessId, seq: u64) {
    x86_64::instructions::interrupts::without_interrupts(|| {
        let mut s = SCHEDULER.lock();
        let action = with_table(|t| {
            let (key, blocked, rax) = match t.tasks.get(&tid) {
                Some(w) if w.seq == seq => (w.key, w.blocked, w.timeout_rax),
                _ => return None,
            };
            t.unqueue(tid, key);
            if blocked {
                t.tasks.remove(&tid);
                Some(rax)
            } else {
                if let Some(w) = t.tasks.get_mut(&tid) {
                    w.woken = true;
                }
                None
            }
        });
        if let Some(rax) = action {
            TIMEOUTS.fetch_add(1, Ordering::Relaxed);
            if let Some(v) = rax {
                crate::kernel::process::PROCESS_MANAGER.lock().set_saved_rax(tid, v as u64);
            }
            s.wake_process(tid);
        }
    });
}

/// Restart-style block from the syscall gate: the handler returned `SYS_BLOCK`
/// after `prepare`, and the gate already rewound the user RIP. Returns true if
/// the task is now Blocked (the caller must dispatch something else).
pub fn commit_restart(tid: ProcessId) -> bool {
    commit(tid, None, None)
}

/// (blocks, wakes, timeouts, early wakes, tasks currently registered).
pub fn stats() -> (u64, u64, u64, u64, usize) {
    let n = with_table(|t| t.tasks.len());
    (
        BLOCKS.load(Ordering::Relaxed),
        WAKES.load(Ordering::Relaxed),
        TIMEOUTS.load(Ordering::Relaxed),
        EARLY_WAKES.load(Ordering::Relaxed),
        n,
    )
}
