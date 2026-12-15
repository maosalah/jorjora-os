//! Security audit journal (security-fix-plan §4 / phase 4).
//!
//! A small, bounded in-kernel record of *denied* security events — capability
//! violations, seccomp denials, exec-signature failures, and bad user pointers —
//! plus a per-process denial counter so repeated probing stands out. Every event
//! is emitted to the serial log (prefixed `[audit]`); the ring buffer keeps the
//! most recent events for `debug_dump()` without growing without bound.

use alloc::collections::BTreeMap;
use spin::Mutex;

use crate::kernel::process::ProcessId;

/// Kinds of denied security event the kernel records. (Exec-signature failures
/// are audited separately via the `[sig] BLOCK` serial log at load time, where no
/// process id exists yet.)
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AuditEvent {
    /// A capability check failed (the `u64` is the capability bit requested).
    CapabilityDenied(u64),
    /// A seccomp filter denied a syscall (the `u64` is the syscall number).
    SeccompDenied(u64),
}

/// Number of recent events retained for inspection.
const RING_CAP: usize = 128;
/// Per-process denial count at which we escalate to a louder warning (repeated
/// denials from one process look like probing/an exploit attempt).
const SUSPICIOUS_THRESHOLD: u64 = 64;

struct AuditState {
    ring: [Option<(ProcessId, AuditEvent)>; RING_CAP],
    head: usize,
    total: u64,
    /// Per-process running denial count (so we can flag repeated offenders).
    per_pid: BTreeMap<ProcessId, u64>,
}

impl AuditState {
    const fn new() -> Self {
        AuditState { ring: [None; RING_CAP], head: 0, total: 0, per_pid: BTreeMap::new() }
    }
}

// A plain `const`-initialized static (NOT lazy_static): the state lives in .bss
// and is built at compile time. A lazy_static here would construct the 128-entry
// AuditState array on the *kernel stack* at first access — which, since the first
// access is `release_process` deep in the first process-exit cleanup chain, blew
// the stack and poisoned the init Once (the post-login crash). Const-init avoids
// any runtime construction, stack growth, or Once entirely.
static AUDIT: Mutex<AuditState> = Mutex::new(AuditState::new());

/// Record a denied security event: serial-log it, retain it in the ring, and bump
/// the offending process's denial counter (warning loudly past the threshold).
pub fn record(pid: ProcessId, event: AuditEvent) {
    let mut a = AUDIT.lock();
    let head = a.head;
    a.ring[head] = Some((pid, event));
    a.head = (head + 1) % RING_CAP;
    a.total = a.total.wrapping_add(1);
    let count = {
        let c = a.per_pid.entry(pid).or_insert(0);
        *c += 1;
        *c
    };
    drop(a);

    match event {
        AuditEvent::CapabilityDenied(cap) => {
            crate::serial_println!("[audit] pid={} capability denied (cap=0x{:x})", pid, cap)
        }
        AuditEvent::SeccompDenied(num) => {
            crate::serial_println!("[audit] pid={} seccomp denied syscall {}", pid, num)
        }
    }
    if count == SUSPICIOUS_THRESHOLD {
        crate::serial_println!(
            "[audit] WARNING: pid={} has hit {} denied security events (possible probing)",
            pid,
            count
        );
    }
}

/// Drop a dead process's audit counter (process-exit cleanup).
pub fn release_process(pid: ProcessId) {
    AUDIT.lock().per_pid.remove(&pid);
}

/// `(total events recorded, processes with at least one denial)` — diagnostics.
pub fn debug_counts() -> (u64, usize) {
    let a = AUDIT.lock();
    (a.total, a.per_pid.len())
}
