//! Out-of-memory handling for USER page faults.
//!
//! When a legitimate user fault cannot get a physical frame, the trap handler
//! calls [`recover`] instead of segfaulting the faulting process:
//!  1. reclaim what is reclaimable without killing anything — clean page-cache
//!     pages, then cold anonymous pages compressed into zram;
//!  2. if a previous OOM victim is still being torn down (a cross-CPU kill frees
//!     its frames at that CPU's next preemption point), just retry the fault;
//!  3. otherwise pick the process with the largest resident set — never pid 0/1,
//!     the compositor, or the filesystem server — log it and kill it, then retry.
//! If the faulting process is itself the best victim (or nothing else can be
//! killed) the handler kills the faulting process with a log line.
//!
//! Kernel-heap exhaustion is a different path (`alloc_error_handler`) and stays a
//! panic: a kernel allocation cannot be failed back to its caller.

use core::sync::atomic::{AtomicU64, Ordering};
use spin::Mutex;
use x86_64::PhysAddr;

use crate::kernel::scheduler::ProcessId;

pub enum OomAction {
    /// Memory was (or is being) freed — re-execute the faulting instruction.
    Retry,
    /// Nothing else to reclaim: terminate the faulting process.
    KillFaulting,
}

static OOM_KILLS: AtomicU64 = AtomicU64::new(0);
/// The last victim and the tick it was killed at.
static LAST_VICTIM: Mutex<Option<(ProcessId, u64)>> = Mutex::new(None);
/// How long to wait for a killed victim's memory before choosing another (ticks).
const VICTIM_GRACE_TICKS: u64 = 300;

pub fn oom_kills() -> u64 {
    OOM_KILLS.load(Ordering::Relaxed)
}

/// Processes the OOM killer must never choose.
fn is_protected(pid: ProcessId, name: &str) -> bool {
    pid <= 1 || name.contains("compositor") || name == "fsd" || name.ends_with("/fsd")
}

/// Resident pages of `pml4` (accounting table, or a locked page-table walk).
fn rss_of(pml4: u64) -> u64 {
    if let Some(r) = super::acct::rss_if_known(pml4) {
        return r;
    }
    let _g = super::RUNTIME_FRAME_ALLOCATOR.lock();
    super::count_user_frames(PhysAddr::new(pml4)) as u64
}

/// See the module docs. Call from the user page-fault path with no lock held.
pub fn recover(faulting_pml4: PhysAddr) -> OomAction {
    // Reclaim first. zram has to make real progress to count: a pass that only
    // squeezes out a handful of pages means memory is full of incompressible or
    // hot data, and retrying would just thrash before the inevitable kill.
    if super::pagecache::shrink(256) > 0 || super::zram::reclaim(256) >= 32 {
        return OomAction::Retry;
    }
    let now = crate::kernel::interrupts::get_ticks();

    // Snapshot candidates (pid, name, pml4) without holding the table across walks.
    let (faulting_pid, procs) = {
        let pm = crate::kernel::process::PROCESS_MANAGER.lock();
        let fp = pm.pid_for_page_table(faulting_pml4.as_u64());
        // (pid, name, pml4, killable, memory-not-yet-released)
        let list: alloc::vec::Vec<(ProcessId, alloc::string::String, u64, bool, bool)> = pm
            .list_processes()
            .into_iter()
            .map(|p| {
                let alive = p.state != crate::kernel::scheduler::ProcessState::Terminated;
                (p.pid, p.name, p.page_table_phys, alive, alive || !p.cleanup_done)
            })
            .collect();
        (fp, list)
    };

    // A victim killed recently whose memory has not been released yet?
    {
        let mut lv = LAST_VICTIM.lock();
        if let Some((v, t)) = *lv {
            // Still alive or not yet cleaned up ⇒ its frames are not back yet.
            let pending = procs.iter().any(|(pid, _, _, _, held)| *pid == v && *held);
            if pending && now.saturating_sub(t) < VICTIM_GRACE_TICKS {
                return OomAction::Retry;
            }
            *lv = None;
        }
    }

    let kernel_pml4 = super::kernel_page_table_phys().map(|p| p.as_u64()).unwrap_or(0);
    let mut best: Option<(ProcessId, &str, u64)> = None;
    for (pid, name, pml4, live, _) in procs.iter() {
        if !*live || *pml4 == 0 || *pml4 == kernel_pml4 || is_protected(*pid, name) {
            continue;
        }
        let rss = rss_of(*pml4);
        if best.map_or(true, |(_, _, r)| rss > r) {
            best = Some((*pid, name.as_str(), rss));
        }
    }
    let (free_now, total) = {
        let (_, usable, _, free) = super::phys_mem_summary();
        (free, usable)
    };
    let Some((victim, vname, vrss)) = best else {
        crate::serial_println!(
            "[oom] out of memory ({} of {} frames free) and no killable process — killing faulting pid {:?}",
            free_now, total, faulting_pid
        );
        OOM_KILLS.fetch_add(1, Ordering::Relaxed);
        return OomAction::KillFaulting;
    };
    if Some(victim) == faulting_pid {
        crate::serial_println!(
            "[oom] out of memory: killing faulting pid {} ({}) — largest resident set, {} KiB",
            victim, vname, vrss * 4
        );
        OOM_KILLS.fetch_add(1, Ordering::Relaxed);
        return OomAction::KillFaulting;
    }
    crate::serial_println!(
        "[oom] out of memory: killed pid {} ({}) rss {} KiB to satisfy a fault in pid {:?} ({} of {} frames free)",
        victim, vname, vrss * 4, faulting_pid, free_now, total
    );
    OOM_KILLS.fetch_add(1, Ordering::Relaxed);
    *LAST_VICTIM.lock() = Some((victim, now));
    crate::kernel::scheduler::terminate_process_with_exit(victim, -9);
    OomAction::Retry
}
