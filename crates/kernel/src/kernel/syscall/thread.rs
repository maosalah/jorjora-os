//! Thread, futex and affinity syscalls (258-265).
//!
//! See `kernel::thread` for the threading design (threads are PCBs sharing a
//! thread-group leader). Every handler here is passed the PROCESS id (`pid`, the
//! tgid) like all other syscalls; the calling THREAD comes from the per-CPU
//! acting-tid slot the syscall entry fills in.
//!
//! Futexes are private (keyed by the process's address space + VA) and use the
//! generic kernel wait queues (`kernel::waitq`), whose commit and wake are
//! serialised by the scheduler lock. `futex_wait` is lost-wakeup free without
//! reading user memory under a lock: the waiter is queued FIRST, then re-reads
//! the word; a wake that lands in between dequeues it and flags it, and the
//! commit-to-block step sees the flag and returns immediately. Timeouts are
//! one-shot entries on the kernel timer heap (`kernel::timer`, ns resolution),
//! not a per-tick scan. `thread_join` blocks on the joined thread's queue.

use core::sync::atomic::{AtomicU64, Ordering};

use crate::kernel::process::{ProcessState, PROCESS_MANAGER};
use crate::kernel::scheduler::{ProcessId, SCHEDULER};
use crate::kernel::waitq::{self, WaitKey};

use super::abi::{SyscallError, SyscallResult, USER_TOP};
use super::copy::{copy_object_from_user, validate_user_range};

// ── Acting thread (per CPU) ──────────────────────────────────────────────────

/// Per-CPU (indexed by local APIC id, like `ACTING_PID`) tid of the thread whose
/// syscall is executing there; 0 = none.
static ACTING_TID: [AtomicU64; 256] = [const { AtomicU64::new(0) }; 256];

pub(super) fn set_acting_tid(tid: ProcessId) {
    let cpu = crate::kernel::smp::current_cpu_id() as usize & 0xFF;
    ACTING_TID[cpu].store(tid, Ordering::Relaxed);
}

/// The thread whose syscall is running on this CPU, if any.
pub fn acting_tid() -> Option<ProcessId> {
    let cpu = crate::kernel::smp::current_cpu_id() as usize & 0xFF;
    match ACTING_TID[cpu].load(Ordering::Relaxed) {
        0 => None,
        t => Some(t),
    }
}

/// The calling thread (falls back to the process's main thread).
pub(super) fn caller_tid(pid: ProcessId) -> ProcessId {
    acting_tid().unwrap_or(pid)
}

/// Commit `val` as the return value of the calling thread's in-flight syscall in
/// its saved context. Handlers that take their caller off the CPU must do this
/// BEFORE it can become runnable elsewhere (see `syscall_interrupt_entry`).
pub(super) fn commit_return(tid: ProcessId, val: i64) {
    x86_64::instructions::interrupts::without_interrupts(|| {
        PROCESS_MANAGER.lock().set_saved_rax(tid, val as u64);
    });
}

/// SYS_RETRY park of the calling thread (one tick, or until a targeted wakeup).
pub(super) fn retry_park(tid: ProcessId, now: u64) {
    x86_64::instructions::interrupts::without_interrupts(|| {
        SCHEDULER.lock().retry_park(tid, now);
    });
}

fn with_sched<R>(f: impl FnOnce(&mut crate::kernel::scheduler::Scheduler) -> R) -> R {
    x86_64::instructions::interrupts::without_interrupts(|| f(&mut SCHEDULER.lock()))
}

fn with_pm<R>(f: impl FnOnce(&mut crate::kernel::process::ProcessManager) -> R) -> R {
    x86_64::instructions::interrupts::without_interrupts(|| f(&mut PROCESS_MANAGER.lock()))
}

/// Is `tid` a live task of process `pid`?
fn task_of(pid: ProcessId, tid: ProcessId) -> bool {
    with_pm(|pm| {
        pm.get_process(tid)
            .map_or(false, |p| p.tgid == pid && p.state != ProcessState::Terminated)
    })
}

// ── Thread lifecycle ─────────────────────────────────────────────────────────

/// `thread_create(entry, stack_top, arg)` → tid.
pub(super) fn sys_thread_create(pid: ProcessId, entry: u64, stack_top: u64, arg: u64) -> SyscallResult {
    if entry == 0 || entry >= USER_TOP {
        return Err(SyscallError::EINVAL);
    }
    if stack_top < 0x1000 || stack_top > USER_TOP {
        return Err(SyscallError::EINVAL);
    }
    // SysV: at function entry rsp ≡ 8 (mod 16), as if `entry` had been called.
    let rsp = (stack_top & !0xF) - 8;
    // The entry point must be mapped user memory and the initial stack slot a
    // writable user mapping of this process — otherwise the new thread would
    // just fault (killing the process) on its first instruction.
    validate_user_range(pid, entry, 1, false)?;
    validate_user_range(pid, rsp, 8, true)?;
    let tid = with_sched(|s| s.create_thread(pid, entry, rsp, arg)).map_err(|e| {
        crate::serial_println!("[thread] create failed for pid={}: {}", pid, e);
        if e == "too many threads" { SyscallError::EAGAIN } else { SyscallError::ESRCH }
    })?;
    crate::serial_println!(
        "[thread] pid={} created tid={} entry={:#x} rsp={:#x}",
        pid, tid, entry, rsp
    );
    Ok(tid as i64)
}

/// `thread_exit(code)`. The last thread of a process ends the process.
pub(super) fn sys_thread_exit(pid: ProcessId, code: i32) -> SyscallResult {
    let tid = caller_tid(pid);
    let detached = with_sched(|s| s.exit_thread(tid, code));
    if detached.is_none() {
        crate::serial_println!("[thread] last thread tid={} exited: pid={} status={}", tid, pid, code);
        crate::kernel::scheduler::terminate_process_with_exit(pid, code);
    }
    // Give this CPU to the next runnable task (the caller never returns).
    let _ = crate::kernel::scheduler::schedule();
    Ok(0)
}

/// `thread_join(tid)` → the joined thread's exit code (u32 bit pattern).
pub(super) fn sys_thread_join(pid: ProcessId, target: u64) -> SyscallResult {
    let me = caller_tid(pid);
    let target = target as ProcessId;
    if target == me || target == pid || target == 0 {
        return Err(SyscallError::EINVAL);
    }
    // Queue first, then check: `exit_thread` wakes this key after marking the
    // thread Terminated, so the exit can't slip between check and block.
    waitq::prepare(me, WaitKey::join(target));
    let res = with_pm(|pm| {
        let state = match pm.get_process(target) {
            Some(p) if p.tgid == pid && p.is_thread() => p.state,
            _ => return Err(SyscallError::ESRCH),
        };
        if state == ProcessState::Terminated {
            Ok(Some(pm.reap_thread(target).unwrap_or(0)))
        } else {
            Ok(None)
        }
    });
    match res {
        Ok(Some(code)) => {
            waitq::cancel(me);
            Ok(code as u32 as i64)
        }
        Ok(None) => Ok(super::SYS_BLOCK), // blocks until the thread exits
        Err(e) => {
            waitq::cancel(me);
            Err(e)
        }
    }
}

/// `gettid()`.
pub(super) fn sys_gettid(pid: ProcessId) -> SyscallResult {
    Ok(caller_tid(pid) as i64)
}

/// `thread_set_fs_base(addr)` — per-thread TLS pointer (IA32_FS_BASE).
pub(super) fn sys_thread_set_fs_base(pid: ProcessId, addr: u64) -> SyscallResult {
    // Must be a canonical user address (a non-canonical value would #GP on the
    // WRMSR in the dispatch path).
    if addr >= USER_TOP {
        return Err(SyscallError::EINVAL);
    }
    let tid = caller_tid(pid);
    with_pm(|pm| {
        if let Some(p) = pm.get_process_mut(tid) {
            p.fs_base = addr;
        }
    });
    crate::kernel::thread::load_fs_base(addr);
    Ok(0)
}

// ── Futexes ──────────────────────────────────────────────────────────────────

fn futex_key(pid: ProcessId, addr: u64) -> Result<(u64, u64), SyscallError> {
    if addr % 4 != 0 {
        return Err(SyscallError::EINVAL);
    }
    let as_key = with_pm(|pm| pm.get_process(pid).map_or(0, |p| p.page_table_phys));
    if as_key == 0 {
        return Err(SyscallError::EFAULT);
    }
    Ok((as_key, addr))
}

/// `futex_wait(addr, expected, timeout_ms, pi_owner)`.
pub(super) fn sys_futex_wait(pid: ProcessId, addr: u64, expected: u64, timeout_ms: u64, pi_owner: u64) -> SyscallResult {
    let key = futex_key(pid, addr)?;
    let tid = caller_tid(pid);
    // Fault the page in / validate before queueing.
    let _: u32 = copy_object_from_user(pid, addr)?;

    // 1. Queue, 2. re-check the word, 3. commit to block (see module doc).
    let wkey = WaitKey::futex(key.0, key.1);
    waitq::prepare(tid, wkey);
    let cur: u32 = match copy_object_from_user(pid, addr) {
        Ok(v) => v,
        Err(e) => {
            waitq::cancel(tid);
            return Err(e);
        }
    };
    if cur != expected as u32 {
        waitq::cancel(tid);
        return Err(SyscallError::EAGAIN);
    }

    // Priority inheritance: boost the lock owner to our priority while we wait.
    let owner = pi_owner as ProcessId;
    if owner != 0 && owner != tid && task_of(pid, owner) {
        let my_prio = with_pm(|pm| pm.get_process(tid).map(|p| p.priority));
        if let Some(prio) = my_prio {
            with_sched(|s| s.pi_boost(owner, prio));
        }
    }

    let deadline = if timeout_ms == 0 {
        None
    } else {
        Some(crate::kernel::timer::now_ns().saturating_add(timeout_ms.saturating_mul(1_000_000)))
    };
    // The value a wake resumes us with; a timeout overwrites it with ETIMEDOUT.
    commit_return(tid, 0);
    let slept = waitq::commit(tid, deadline, Some(-110));
    if slept {
        // Off the CPU: hand it to the next runnable task. The syscall return
        // path sees we are no longer current and dispatches it.
        let _ = crate::kernel::scheduler::schedule();
    }
    Ok(0)
}

/// `futex_wake(addr, n)` → number of waiters woken. Also drops any
/// priority-inheritance boost the caller received while holding the lock.
pub(super) fn sys_futex_wake(pid: ProcessId, addr: u64, n: u64) -> SyscallResult {
    let key = futex_key(pid, addr)?;
    let tid = caller_tid(pid);
    let n = if n > usize::MAX as u64 { usize::MAX } else { n as usize };
    let woke = with_sched(|s| {
        let woke = waitq::wake_locked(s, WaitKey::futex(key.0, key.1), n);
        s.pi_restore(tid);
        woke
    });
    Ok(woke as i64)
}

// ── Affinity ─────────────────────────────────────────────────────────────────

/// `sched_setaffinity(tid, mask)`.
pub(super) fn sys_sched_setaffinity(pid: ProcessId, target: u64, mask: u64) -> SyscallResult {
    let me = caller_tid(pid);
    let target = if target == 0 { me } else { target as ProcessId };
    // Only threads of the calling process.
    if !task_of(pid, target) {
        return Err(SyscallError::ESRCH);
    }
    if mask == u64::MAX {
        let cur = with_pm(|pm| pm.get_process(target).map_or(0, |p| p.cpu_mask));
        return Ok((cur & (i64::MAX as u64)) as i64);
    }
    let ncpu = crate::kernel::smp::cpu_count().max(1).min(64);
    let online: u64 = if ncpu >= 64 { u64::MAX } else { (1u64 << ncpu) - 1 };
    if mask != 0 && mask & online == 0 {
        return Err(SyscallError::EINVAL);
    }
    if !with_sched(|s| s.set_affinity(target, mask)) {
        return Err(SyscallError::ESRCH);
    }
    // Pinning ourselves away from this CPU: give it up now so a permitted CPU
    // picks us from the shared run queue.
    let here = crate::kernel::smp::cpu_index();
    if target == me && mask != 0 && here < 64 && mask & (1u64 << here) == 0 {
        commit_return(me, 0);
        let _ = crate::kernel::scheduler::schedule();
    }
    Ok(0)
}

// ── Priorities (nice), monotonic clock, scheduler stats (294-297) ────────────

/// Tasks named by `(which, who)` from the caller's point of view.
fn priority_targets(pid: ProcessId, which: u64, who: u64) -> Result<alloc::vec::Vec<ProcessId>, SyscallError> {
    match which {
        mikro_abi::PRIO_PROCESS => {
            let target = if who == 0 { pid } else { who as ProcessId };
            let target = with_pm(|pm| pm.tgid_of(target)).ok_or(SyscallError::ESRCH)?;
            if target != pid {
                // Another process: only one's own (same uid), unless root.
                let caller_uid = super::process_uid(pid);
                if caller_uid != 0 && super::process_uid(target) != caller_uid {
                    return Err(SyscallError::EPERM);
                }
            }
            let mut v = with_pm(|pm| {
                if pm.get_process(target).map_or(true, |p| p.state == ProcessState::Terminated) {
                    return None;
                }
                Some(pm.live_threads(target))
            })
            .ok_or(SyscallError::ESRCH)?;
            v.push(target);
            Ok(v)
        }
        mikro_abi::PRIO_THREAD => {
            let tid = if who == 0 { caller_tid(pid) } else { who as ProcessId };
            if !task_of(pid, tid) {
                return Err(SyscallError::ESRCH);
            }
            Ok(alloc::vec![tid])
        }
        _ => Err(SyscallError::EINVAL),
    }
}

/// `setpriority(which, who, nice)` — see `mikro_abi::SYS_SETPRIORITY`.
pub(super) fn sys_setpriority(pid: ProcessId, which: u64, who: u64, nice: u64) -> SyscallResult {
    let nice = (nice as i64).clamp(-20, 19) as i8;
    let targets = priority_targets(pid, which, who)?;
    if nice < 0 {
        // Above Normal priority is a privilege (it can starve others).
        crate::kernel::security::check_permission(pid, crate::kernel::security::Capability::PROC_SCHED)
            .map_err(|_| SyscallError::EPERM)?;
    }
    let mut any = false;
    with_sched(|s| {
        for t in &targets {
            any |= s.set_nice(*t, nice);
        }
    });
    if !any {
        return Err(SyscallError::ESRCH);
    }
    Ok(0)
}

/// `getpriority(which, who)` → `20 - nice`.
pub(super) fn sys_getpriority(pid: ProcessId, which: u64, who: u64) -> SyscallResult {
    let targets = priority_targets(pid, which, who)?;
    // PRIO_PROCESS → the main thread (pushed last); PRIO_THREAD → the thread.
    let t = *targets.last().ok_or(SyscallError::ESRCH)?;
    let nice = with_sched(|s| s.nice_of(t));
    Ok(20 - nice as i64)
}

/// `clock_ns()` → monotonic nanoseconds since boot.
pub(super) fn sys_clock_ns() -> SyscallResult {
    Ok((crate::kernel::timer::now_ns() & (i64::MAX as u64)) as i64)
}

/// `sched_stats(buf, max)` → `SchedCpuStat` records written (one per online CPU).
pub(super) fn sys_sched_stats(pid: ProcessId, buf: u64, max: u64) -> SyscallResult {
    use mikro_abi::SchedCpuStat;
    let online = crate::kernel::smp::online_mask();
    let mut recs: alloc::vec::Vec<SchedCpuStat> = alloc::vec::Vec::new();
    with_sched(|s| {
        for c in 0..crate::kernel::gdt::MAX_CPUS {
            if online & (1u64 << c) == 0 {
                continue;
            }
            let (q, run, st) = s.cpu_snapshot(c);
            recs.push(SchedCpuStat {
                cpu: c as u64,
                queued: q as u64,
                running: run,
                dispatches: st.dispatches,
                steals: st.steals,
                balance_pulls: st.balance_pulls,
                migrations: st.migrations,
                aged_picks: st.aged_picks,
                kicks: crate::kernel::smp::kicks_received(c),
                ticks: if c == 0 {
                    crate::kernel::interrupts::get_ticks()
                } else {
                    crate::kernel::smp::ap_ticks(c as u32)
                },
            });
        }
    });
    let n = recs.len().min(max as usize);
    if n == 0 {
        return Ok(0);
    }
    let size = core::mem::size_of::<SchedCpuStat>();
    let bytes = unsafe { core::slice::from_raw_parts(recs.as_ptr() as *const u8, n * size) };
    super::copy::copy_to_user(pid, buf, bytes)?;
    Ok(n as i64)
}
