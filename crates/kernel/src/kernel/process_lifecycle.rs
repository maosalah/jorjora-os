//! Centralized process-exit cleanup.
//!
//! One owner for releasing **every** per-process kernel resource when a process
//! terminates — whatever the cause (`exit`, `kill`, OOM/page-fault kill, a failed
//! `exec`, or a service the daemon stops). The scheduler still owns the scheduler-
//! internal teardown (drop the PCB from the ready queue, terminate the process's
//! threads, reap the zombie); but every *subsystem* a process can own state in is
//! released here, in one ordered sequence, so no exit path can silently forget one.
//!
//! Before this module the sequence was inlined in the scheduler and three
//! subsystems were missing entirely — a process's IPC mailbox, its shared-memory
//! attachments, and its sandbox/seccomp policy all leaked across exits. They are
//! now part of the single path. `debug_counts()` exposes the leak-prone counters
//! so a spawn/exit stress loop can confirm they stay flat.
//!
//! Ordering note: subsystem state (files, IPC, SHM, sandbox, security) is released
//! before the address space is destroyed, and the GUI-terminal capture exit-code
//! stamp runs last — it must happen before the scheduler reaps the PCB.

use crate::kernel::scheduler::ProcessId;

/// Release all per-process kernel resources for a terminating process.
///
/// Called by the scheduler's single termination path once the PCB + threads are
/// being torn down. `notify_services` is `false` when the service daemon itself is
/// stopping a service (avoids re-entering its restart logic).
///
/// LOCK INVARIANT (do not violate): this may run with the global `SCHEDULER` lock
/// HELD. The normal exit paths (`scheduler::terminate_process_with_exit` and
/// siblings) deliberately RELEASE the lock before calling this — but the
/// OOM-recovery path (`Scheduler::terminate_process_with_exit_notify`) calls it
/// while holding the lock, because it must make an atomic kill/reset/halt decision
/// and cannot release it. So this code must stay correct for the locked case:
/// NOTHING in the transitive call graph below may take `scheduler::SCHEDULER.lock()`
/// — `spin::Mutex` is non-reentrant, so doing so hard-hangs the CPU on the OOM path.
/// The service daemon deliberately DEFERS restarts to its `pending_restarts` queue
/// (drained later, off this lock) precisely for this reason; any new subsystem hook
/// added here must do the same.
pub fn on_process_exit(pid: ProcessId, exit_code: i32, notify_services: bool) {
    // Service supervisor + job table first — they may inspect exit metadata.
    if notify_services {
        crate::kernel::serviced::SERVICE_DAEMON.lock().on_process_exit(pid, exit_code);
    }
    crate::kernel::serviced::JOB_TABLE.lock().on_process_exit(pid);

    // Syscall-owned resources: open files/sockets, cwd, user-driver grants.
    crate::kernel::syscall::close_process_files(pid);
    // R2: release any outstanding user-space FS-server RPC slot.
    crate::kernel::syscall::fsd_release_process(pid);
    // R6: drop any IRQ→message subscriptions held by the process.
    crate::kernel::irq_msg::release_process(pid);
    // IPC mailbox + any undelivered messages.
    crate::kernel::ipc::cleanup_process(pid);
    // Shared-memory attachment records (frames are reclaimed with the address
    // space below; this just drops the per-process bookkeeping + refcounts).
    crate::kernel::shm::release_process(pid);
    // Sandbox + seccomp policy entries.
    crate::kernel::sandbox::destroy(pid);
    // Security audit per-process denial counter.
    crate::kernel::audit::release_process(pid);
    // Security context (credentials/capabilities).
    crate::kernel::security::SECURITY.write().unregister_process(pid);
    // Address space (page tables + frames).
    crate::kernel::memory::protection::destroy_address_space(pid);
    // Shell foreground bookkeeping.
    crate::shell::on_foreground_process_exit(pid, exit_code);
    // Stamp the exit code into any GUI-terminal capture job. Must precede the
    // scheduler's reap (after which the PCB is gone).
    crate::kernel::syscall::term_capture_on_exit(pid, exit_code);
}

/// Log per-subsystem live resource counts. A repeated spawn/exit loop should
/// leave these flat once `on_process_exit` runs; growth signals a cleanup leak.
pub fn debug_counts() {
    crate::serial_println!(
        "[lifecycle] counts: fd_tables={} ipc_mailboxes={} shm_attachments={} sandboxes={}",
        crate::kernel::syscall::fd_table_count(),
        crate::kernel::ipc::mailbox_count(),
        crate::kernel::shm::attachment_count(),
        crate::kernel::sandbox::count(),
    );
}
