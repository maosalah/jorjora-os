//! GUI terminal job capture.
//!
//! When a GUI terminal launches a program via `sys_term_spawn`, the child runs as
//! a normal scheduled Ring-3 process — but the OS has no text console for it to
//! print on (the compositor owns the framebuffer). So each such child gets a
//! `TermJob`: its stdout/stderr writes are buffered here instead of being painted
//! to the (invisible) VGA grid, and the terminal drains the buffer + reads the
//! exit status asynchronously via `sys_term_poll`. This module owns that buffer
//! map and the small API the file/spawn/exit syscall bodies use to touch it.

use alloc::collections::BTreeMap;
use alloc::vec::Vec;
use lazy_static::lazy_static;
use spin::Mutex;

use crate::kernel::scheduler::ProcessId;

use super::abi::SyscallError;

/// Cap on a single job's pending (undrained) output. The terminal polls every
/// frame, so this is only ever approached by a runaway producer; we keep the
/// newest bytes and drop the oldest so the buffer can't grow without bound.
const TERM_OUT_CAP: usize = 128 * 1024;

struct TermJob {
    /// The process that spawned this child (the GUI terminal) — the only process
    /// allowed to read the child's output or inject its stdin. Without this, any
    /// process that guessed the child pid could steal output or inject commands.
    owner: ProcessId,
    out: Vec<u8>,
    /// Pending stdin for the child, fed by the GUI terminal via `sys_term_input`
    /// and drained by the child's `read(fd 0)`. Keeps an interactive child's
    /// keyboard input isolated from the global console stdin queue (which the
    /// compositor itself drains).
    input: Vec<u8>,
    exited: bool,
    exit_code: i32,
    /// Output bytes dropped because the buffer hit `TERM_OUT_CAP` (the terminal
    /// surfaces this so it can show a truncation indicator).
    dropped: u64,
    /// The owner exited while this child was still running: nobody can drain it
    /// any more, so output is discarded and the record goes when the child exits.
    orphaned: bool,
}

/// Cap on concurrently tracked jobs per owner. Each job can pin up to
/// `TERM_OUT_CAP + TERM_IN_CAP` of kernel heap until drained.
pub(super) const MAX_TERM_JOBS_PER_OWNER: usize = 32;

/// Cap on a single job's pending (unread) stdin.
pub(super) const TERM_IN_CAP: usize = 16 * 1024;

/// Run state + pending-byte report returned to userland by `sys_term_poll`.
/// Wire layout now lives in the shared ABI crate (single source of truth); the
/// `sys_term_poll` body (in the sibling `gui` module) constructs it via this
/// re-export, which is why it stays `pub(super)`.
pub(super) use mikro_abi::TermStatus as SysTermStatus;

lazy_static! {
    static ref TERM_JOBS: Mutex<BTreeMap<ProcessId, TermJob>> = Mutex::new(BTreeMap::new());
}

/// Register a freshly-spawned `child` owned by `owner` (the spawning terminal).
pub(super) fn term_register(owner: ProcessId, child: ProcessId) {
    TERM_JOBS.lock().insert(
        child,
        TermJob {
            owner,
            out: Vec::new(),
            input: Vec::new(),
            exited: false,
            exit_code: 0,
            dropped: 0,
            orphaned: false,
        },
    );
}

/// Number of job records currently held for `owner` (see `MAX_TERM_JOBS_PER_OWNER`).
pub(super) fn term_job_count(owner: ProcessId) -> usize {
    TERM_JOBS.lock().values().filter(|j| j.owner == owner && !j.orphaned).count()
}

/// If `pid` is a captured terminal job, drain up to `max` bytes of its pending
/// stdin and return them (possibly empty). Returns None for non-captured pids
/// (those read the global console stdin queue instead). Keyed by the *child*
/// pid — the child reads its own stdin, so no ownership check applies here.
pub(super) fn term_read_stdin(pid: ProcessId, max: usize) -> Option<Vec<u8>> {
    let mut jobs = TERM_JOBS.lock();
    let job = jobs.get_mut(&pid)?;
    let n = max.min(job.input.len());
    Some(job.input.drain(..n).collect())
}

/// Append keyboard input to a captured child's stdin, on behalf of `owner`.
/// Returns the number of bytes accepted (may be < `data.len()` if the stdin
/// buffer is near `TERM_IN_CAP`). Errors if the job is unknown (`ESRCH`) or owned
/// by another process (`EPERM`) — so one terminal cannot inject into another's
/// child.
pub(super) fn term_push_input(owner: ProcessId, child: ProcessId, data: &[u8]) -> Result<usize, SyscallError> {
    let mut jobs = TERM_JOBS.lock();
    let job = jobs.get_mut(&child).ok_or(SyscallError::ESRCH)?;
    if job.owner != owner {
        return Err(SyscallError::EPERM);
    }
    let space = TERM_IN_CAP.saturating_sub(job.input.len());
    let accepted = data.len().min(space);
    job.input.extend_from_slice(&data[..accepted]);
    Ok(accepted)
}

/// If `pid` is a captured terminal job, append its console write and report
/// `true` (so the caller skips the VGA text path). Otherwise `false`. Keyed by
/// the *child* pid (the child writes its own output); over-cap bytes are dropped
/// oldest-first and counted in `dropped`.
pub(super) fn term_capture_write(pid: ProcessId, data: &[u8]) -> bool {
    let mut jobs = TERM_JOBS.lock();
    let Some(job) = jobs.get_mut(&pid) else {
        return false;
    };
    if job.orphaned {
        return true; // no reader left: swallow, don't buffer
    }
    job.out.extend_from_slice(data);
    if job.out.len() > TERM_OUT_CAP {
        let drop = job.out.len() - TERM_OUT_CAP;
        job.out.drain(..drop);
        job.dropped = job.dropped.saturating_add(drop as u64);
    }
    true
}

/// Drain up to `max` bytes of a captured job's pending output and read its run
/// state, for `sys_term_poll`, on behalf of `owner`. Returns
/// `(bytes, alive, exit_code, dropped)`. A job owned by another process yields
/// `EPERM` (no output leak). An unknown/already-reaped job yields a benign dead
/// status (`alive=false`, no bytes) — the terminal uses that to detect a finished
/// child. Once a job has exited *and* its output is fully drained, its record is
/// dropped.
pub(super) fn term_poll(
    owner: ProcessId,
    child: ProcessId,
    max: usize,
) -> Result<(Vec<u8>, bool, i32, u64), SyscallError> {
    let (bytes, alive, exit_code, dropped, remove) = {
        let mut jobs = TERM_JOBS.lock();
        match jobs.get_mut(&child) {
            Some(job) if job.owner != owner => return Err(SyscallError::EPERM),
            Some(job) => {
                let n = max.min(job.out.len());
                let bytes: Vec<u8> = job.out.drain(..n).collect();
                let remove = job.exited && job.out.is_empty();
                (bytes, !job.exited, job.exit_code, job.dropped, remove)
            }
            // Unknown / already-cleaned-up job: report a dead process, no bytes.
            None => (Vec::new(), false, 0, 0, false),
        }
    };
    if remove {
        TERM_JOBS.lock().remove(&child);
    }
    Ok((bytes, alive, exit_code, dropped))
}

/// Record a captured process's exit. Called from the central termination path so
/// both `exit()` and `kill()` are covered. No-op for non-captured pids.
pub fn term_capture_on_exit(pid: ProcessId, exit_code: i32) {
    let mut jobs = TERM_JOBS.lock();
    // `pid` as a captured child: stamp its exit (or drop it if its owner is gone).
    let orphan_done = match jobs.get_mut(&pid) {
        Some(job) => {
            job.exited = true;
            job.exit_code = exit_code;
            job.orphaned
        }
        None => false,
    };
    if orphan_done {
        jobs.remove(&pid);
    }
    // `pid` as an owner: nobody will ever poll its jobs again. Free finished
    // ones now; orphan live ones (freed when they exit). Without this a process
    // that spawns and never polls leaks up to ~144 KiB of kernel heap per child.
    jobs.retain(|_, j| !(j.owner == pid && j.exited));
    for j in jobs.values_mut().filter(|j| j.owner == pid) {
        j.orphaned = true;
        j.out = Vec::new();
        j.input = Vec::new();
    }
}
