//! Process + system-info syscalls.
//!
//! Lifecycle (`exit`/`wait`/`kill`/`yield`/`sleep`), identity (`getpid`/`getppid`),
//! credentials (`getuid`/`getgid`/`setuid`/`setgid`), program loading
//! (`spawn` — create a new process without replacing the caller; `exec` — replace
//! the caller's image), and read-only system info (`uname`/`sysinfo`/`procinfo`).
//! Loading is capability-gated (`FS_EXEC`/`PROC_CREATE`) and sandbox-checked; the
//! `Sys*` structs marshal the info records to userland.

use crate::kernel::scheduler::ProcessId;
use crate::kernel::security::{Capability, SECURITY};
use crate::servers::filesystem::FILESYSTEM;

use super::abi::{SyscallError, SyscallResult, MAX_PATH_LEN};
use super::copy::*;
use super::path::{inherit_process_cwd, resolve_path};
use super::{fill_fixed, fs_error_to_syscall, sandbox_check};

// All these wire layouts live in the shared ABI crate (single source of truth);
// `uname`/`uptime`/`sysinfo` Ring-3 binaries mirror SysUname/SysInfo.
use mikro_abi::{ProcInfo as SysProcInfo, SessionInfo as SysSessionInfo, SysUname, SysInfo};


fn proc_state_code(state: crate::kernel::scheduler::ProcessState) -> u32 {
    match state {
        crate::kernel::scheduler::ProcessState::Ready => 1,
        crate::kernel::scheduler::ProcessState::Running => 2,
        crate::kernel::scheduler::ProcessState::Waiting => 3,
        crate::kernel::scheduler::ProcessState::Sleeping => 4,
        crate::kernel::scheduler::ProcessState::Blocked => 5,
        crate::kernel::scheduler::ProcessState::Terminated => 6,
    }
}

fn proc_priority_code(priority: crate::kernel::scheduler::Priority) -> u32 {
    priority as u32
}

/// Is this process a public system service (path under /system or /services)?
/// Such processes stay visible in `procinfo` to any caller so clients can still
/// discover them by name (e.g. the compositor); see `sys_procinfo` (8.5).
fn is_system_service(name: &[u8; 32]) -> bool {
    name.starts_with(b"/System/") || name.starts_with(b"/System/Services/")
}

// Build the cheap metadata for a process. `mem_kb` is left 0 here: resident
// memory needs a page-table walk (count_user_frames), which is too expensive to
// run for every process on every procinfo call — and MUST NOT run while the
// scheduler lock is held (it would starve the timer interrupt and hang the box).
// sys_procinfo fills mem_kb for the single returned entry, lock-free.
fn proc_info_from_process(process: crate::kernel::scheduler::Process) -> SysProcInfo {
    let mut info = SysProcInfo {
        pid: process.pid,
        ppid: process.parent_pid.unwrap_or(0),
        state: proc_state_code(process.state),
        priority: proc_priority_code(process.priority),
        uid: process.owner_uid,
        exit_code: process.exit_code,
        name: [0; 32],
        cpu_ticks: process.cpu_ticks,
        mem_kb: 0,
        disk_bytes: process.disk_bytes,
        net_bytes: process.net_bytes,
    };
    fill_fixed(&mut info.name, process.name.as_bytes());
    info
}

pub(super) fn sys_exit(pid: ProcessId, status: i32) -> SyscallResult {
    crate::serial_println!("[syscall] exit: pid={} status={}", pid, status);
    // Terminate the process in the scheduler/process table
    crate::kernel::scheduler::terminate_process_with_exit(pid, status);
    // Yield – the timer interrupt will pick the next runnable process.
    let _ = crate::kernel::scheduler::schedule();
    // This return value is never seen by the exited process but must satisfy the
    // type system; the iretq in the interrupt epilogue will switch contexts.
    Ok(status as i64)
}

pub(super) fn sys_getpid(pid: ProcessId) -> SyscallResult {
    Ok(pid as i64)
}

pub(super) fn sys_getppid(pid: ProcessId) -> SyscallResult {
    let scheduler = crate::kernel::scheduler::SCHEDULER.lock();
    if let Some(process) = scheduler.get_process(pid) {
        Ok(process.parent_pid.unwrap_or(0) as i64)
    } else {
        Err(SyscallError::ESRCH)
    }
}

/// `wait(target)` — reap a terminated child and return its status, encoded as
/// `(child_pid << 32) | (exit_code as u32)`. `target` = a child's pid, or 0 /
/// `u64::MAX` (`WAIT_ANY`) for any child. Blocks (SYS_RETRY, woken early when a
/// child exits) while the matching child is still running; ECHILD only when the
/// caller has no such child (live or zombie). Children of init are reaped by the
/// kernel at exit (init never waits), so init itself always ends up with ECHILD.
pub(super) fn sys_wait(pid: ProcessId, target_pid: u64) -> SyscallResult {
    let target = if target_pid == 0 || target_pid == u64::MAX { None } else { Some(target_pid as ProcessId) };
    // Queue on this process's child-exit wait queue BEFORE checking (lost-wakeup
    // free: `Scheduler::finish_exit` wakes it after the child became reapable).
    let tid = super::thread::caller_tid(pid);
    crate::kernel::waitq::prepare(tid, crate::kernel::waitq::WaitKey::child(pid));
    let mut pm = crate::kernel::process::PROCESS_MANAGER.lock();
    if let Some((child_pid, exit_code)) = pm.reap_child(pid, target) {
        pm.set_child_wait(pid, false);
        crate::kernel::waitq::cancel(tid);
        return Ok(((child_pid as i64) << 32) | (exit_code as u32 as i64));
    }
    if !pm.has_child(pid, target) {
        pm.set_child_wait(pid, false);
        crate::kernel::waitq::cancel(tid);
        return Err(SyscallError::ECHILD);
    }
    // A matching child is alive (or its exit cleanup is still finishing):
    // block until a child exits (no per-tick polling).
    pm.set_child_wait(pid, true);
    Ok(super::SYS_BLOCK)
}

pub(super) fn sys_yield(pid: ProcessId) -> SyscallResult {
    // Trigger reschedule. The caller (requeued Ready) may be picked up by
    // another CPU before this syscall returns, so commit the result first.
    super::thread::commit_return(super::thread::caller_tid(pid), 0);
    let _ = crate::kernel::scheduler::schedule();
    Ok(0)
}

/// Put the calling THREAD to sleep (not the process's main thread).
fn sleep_caller(pid: ProcessId, ticks: u64) {
    let tid = super::thread::caller_tid(pid);
    super::thread::commit_return(tid, 0);
    let now = crate::kernel::interrupts::get_ticks();
    crate::kernel::scheduler::sleep_process_ticks(tid, ticks, now);
    let _ = crate::kernel::scheduler::schedule();
}

pub(super) fn sys_sleep(pid: ProcessId, ticks: u64) -> SyscallResult {
    sleep_caller(pid, ticks.max(1));
    Ok(0)
}

/// `nanosleep(seconds, nanoseconds)` — sleep for a POSIX-style timespec duration.
/// A one-shot deadline on the kernel timer heap (`kernel::timer`): the BSP's
/// LAPIC one-shot fires it between ticks, so resolution is ~µs rather than the
/// 10 ms tick (before timer calibration it degrades to the tick). Returns 0
/// when the full time elapsed.
pub(super) fn sys_nanosleep(pid: ProcessId, secs: u64, nanos: u64) -> SyscallResult {
    let ns = secs.saturating_mul(1_000_000_000).saturating_add(nanos.min(999_999_999));
    let tid = super::thread::caller_tid(pid);
    let deadline = crate::kernel::timer::now_ns().saturating_add(ns.max(1));
    super::thread::commit_return(tid, 0);
    crate::kernel::waitq::prepare(tid, crate::kernel::waitq::WaitKey::sleep(tid));
    if crate::kernel::waitq::commit(tid, Some(deadline), Some(0)) {
        let _ = crate::kernel::scheduler::schedule();
    }
    Ok(0)
}

/// Signals understood by `kill` (POSIX numbering). Minimal model:
/// - `SIGKILL` (9): terminate immediately (exit code -9).
/// - `SIGTERM` (15), `SIGINT` (2), `SIGHUP` (1) — "soft" signals: set a pending
///   bit the target reads (and clears) with `sig_pending()`. If it hasn't called
///   `sig_pending()` within `SIG_ESCALATE_TICKS` (5 s) it is killed with exit code
///   -<sig>. A process that acknowledges is trusted to exit on its own.
/// - `0`: no signal; just the permission + existence check.
/// Anything else is EINVAL. (Numbers live in `mikro_abi`.)
use mikro_abi::{SIGHUP, SIGINT, SIGKILL, SIGTERM};

/// Authorize and deliver `signal` to one process (see the signal list above).
fn signal_one(pid: ProcessId, target_pid: ProcessId, signal: i32) -> Result<(), SyscallError> {
    // Signals act on processes: a thread id names its whole process.
    let target_pid = crate::kernel::process::PROCESS_MANAGER
        .lock()
        .tgid_of(target_pid)
        .unwrap_or(target_pid);
    if target_pid == 0 || target_pid == 1 {
        return Err(SyscallError::EPERM);
    }

    // OWNERSHIP: holding PROC_SIGNAL is not a licence to kill ANY process. A caller
    // may signal only its own processes (same owner uid); only root (uid 0) may
    // signal across users. Without this, any process with PROC_SIGNAL could
    // terminate another user's processes — a cross-user denial of service.
    {
        let caller_uid = super::process_uid(pid);
        if caller_uid != 0 && super::process_uid(target_pid) != caller_uid {
            return Err(SyscallError::EPERM);
        }
    }

    // Liveness check under a short-lived guard, then DROP it: the termination free
    // function takes the SCHEDULER lock itself (and releases it around cleanup), so
    // the caller must not be holding it. A racing exit between the two is benign —
    // `terminate_process_with_exit` returns false for an already-dead pid.
    {
        let scheduler = crate::kernel::scheduler::SCHEDULER.lock();
        match scheduler.get_process(target_pid) {
            Some(process) if process.state != crate::kernel::scheduler::ProcessState::Terminated => {}
            _ => return Err(SyscallError::ESRCH),
        }
    }

    match signal {
        0 => Ok(()),
        SIGKILL => {
            if crate::kernel::scheduler::terminate_process_with_exit(target_pid, -SIGKILL) {
                Ok(())
            } else {
                Err(SyscallError::ESRCH)
            }
        }
        SIGTERM | SIGINT | SIGHUP => {
            let deadline = crate::kernel::interrupts::get_ticks()
                .saturating_add(crate::kernel::scheduler::SIG_ESCALATE_TICKS);
            let raised = crate::kernel::process::PROCESS_MANAGER
                .lock()
                .raise_signal(target_pid, signal as u32, deadline);
            if !raised {
                return Err(SyscallError::ESRCH);
            }
            crate::kernel::scheduler::note_sig_deadline(deadline);
            Ok(())
        }
        _ => Err(SyscallError::EINVAL),
    }
}

/// `kill(target, signal)`. `target` > 0 signals that pid; a NEGATIVE target
/// (as i64) signals every live member of process group `-target` the caller may
/// signal (the caller itself last). Requires PROC_SIGNAL. A group kill succeeds
/// if at least one member was signalled (ESRCH if the group is empty, EPERM if
/// every member was refused).
pub(super) fn sys_kill(pid: ProcessId, target_pid: u64, signal: i32) -> SyscallResult {
    let security = SECURITY.read();

    if !security.check_capability(pid, Capability::PROC_SIGNAL) {
        return Err(SyscallError::EPERM);
    }

    drop(security);

    if !matches!(signal, 0 | SIGHUP | SIGINT | SIGKILL | SIGTERM) {
        return Err(SyscallError::EINVAL);
    }

    let t = target_pid as i64;
    if t >= 0 {
        signal_one(pid, target_pid as ProcessId, signal)?;
        return Ok(0);
    }

    // Group kill. pgids 0/1 (idle/init) are never valid targets.
    let pgid = t.unsigned_abs() as ProcessId;
    if pgid <= 1 {
        return Err(SyscallError::EINVAL);
    }
    let mut members = crate::kernel::process::PROCESS_MANAGER.lock().group_members(pgid);
    if members.is_empty() {
        return Err(SyscallError::ESRCH);
    }
    // Signal ourselves last, so a self-inflicted SIGKILL can't cut the loop short.
    members.sort_by_key(|&m| m == pid);
    let mut delivered = 0i64;
    let mut last_err = SyscallError::ESRCH;
    for m in members {
        match signal_one(pid, m, signal) {
            Ok(()) => delivered += 1,
            Err(e) => last_err = e,
        }
    }
    if delivered == 0 {
        return Err(last_err);
    }
    Ok(0)
}

/// `sig_pending()` → the caller's pending soft-signal bitmask (bit n = signal n),
/// cleared by the read. Acknowledging also cancels the SIGTERM→kill escalation:
/// a process that polls this is expected to shut down cleanly on SIGTERM.
pub(super) fn sys_sig_pending(pid: ProcessId) -> SyscallResult {
    let mask = crate::kernel::process::PROCESS_MANAGER.lock().take_sig_pending(pid);
    Ok(mask as i64)
}

/// `setpgid(target, pgid)`. `target` 0 = the caller; `pgid` 0 = `target`'s own
/// pid (make it a group leader); `pgid` = `SETPGID_QUERY` (u64::MAX) changes
/// nothing and just returns `target`'s current pgid. Otherwise returns 0.
///
/// Rules: the caller may move itself or one of its children, and only one owned by
/// the same uid (or be root); the destination group must be `target`'s own pid
/// (new group) or an existing group that has a live member owned by the same uid —
/// a process can't join a foreign user's group to become a kill(-pgid) bystander.
pub(super) fn sys_setpgid(pid: ProcessId, target: u64, pgid: u64) -> SyscallResult {
    use crate::kernel::process::{ProcessState, PROCESS_MANAGER};
    let target = if target == 0 { pid } else { target as ProcessId };
    if pgid == mikro_abi::SETPGID_QUERY {
        return match PROCESS_MANAGER.lock().get_process(target) {
            Some(p) if p.state != ProcessState::Terminated => Ok(p.pgid as i64),
            _ => Err(SyscallError::ESRCH),
        };
    }
    let new_pgid = if pgid == 0 { target } else { pgid as ProcessId };
    let caller_uid = super::process_uid(pid);
    let target_uid = super::process_uid(target);
    if caller_uid != 0 && target_uid != caller_uid {
        return Err(SyscallError::EPERM);
    }
    if new_pgid <= 1 {
        return Err(SyscallError::EINVAL);
    }
    // Snapshot group membership first: process_uid takes the SECURITY lock, which
    // must not be taken while holding PROCESS_MANAGER.
    let members = PROCESS_MANAGER.lock().group_members(new_pgid);
    if new_pgid != target && !members.iter().any(|&m| super::process_uid(m) == target_uid) {
        return Err(SyscallError::EPERM);
    }
    let mut pm = PROCESS_MANAGER.lock();
    match pm.get_process_mut(target) {
        Some(p) if p.state != ProcessState::Terminated => {
            if target != pid && p.parent_pid != Some(pid) {
                return Err(SyscallError::ESRCH); // neither self nor a child
            }
            p.pgid = new_pgid;
            Ok(0)
        }
        _ => Err(SyscallError::ESRCH),
    }
}

pub(super) fn sys_uname(pid: ProcessId, buf_ptr: u64) -> SyscallResult {
    let mut uname = SysUname {
        sysname: [0; 32],
        nodename: [0; 32],
        release: [0; 32],
        version: [0; 64],
        machine: [0; 32],
    };
    fill_fixed(&mut uname.sysname, b"MikroOS");
    fill_fixed(&mut uname.nodename, b"mikro");
    fill_fixed(&mut uname.release, b"0.1.0");
    fill_fixed(&mut uname.version, b"MikroOS kernel");
    #[cfg(target_arch = "x86_64")]
    fill_fixed(&mut uname.machine, b"x86_64");
    #[cfg(target_arch = "aarch64")]
    fill_fixed(&mut uname.machine, b"aarch64");
    copy_object_to_user(pid, buf_ptr, &uname)?;
    Ok(0)
}

pub(super) fn sys_sysinfo(pid: ProcessId, buf_ptr: u64) -> SyscallResult {
    let (_, _, allocated, peak, frames) = crate::kernel::memory::get_stats();
    // Zombies (Terminated PCBs awaiting their parent's wait()) aren't processes
    // any more; don't count them.
    let process_count = crate::kernel::scheduler::SCHEDULER
        .lock()
        .list_processes()
        .iter()
        .filter(|p| p.state != crate::kernel::scheduler::ProcessState::Terminated)
        .count() as u32;
    let info = SysInfo {
        uptime_ticks: crate::kernel::interrupts::get_ticks(),
        heap_allocated: allocated as u64,
        heap_peak: peak as u64,
        frames_allocated: frames,
        process_count,
        mem_unit: 1,
    };
    copy_object_to_user(pid, buf_ptr, &info)?;
    Ok(0)
}

pub(super) fn sys_getuid(pid: ProcessId) -> SyscallResult {
    let security = SECURITY.read();
    if let Some(ctx) = security.get_context(pid) {
        Ok(ctx.uid as i64)
    } else {
        Err(SyscallError::ESRCH)
    }
}
pub(super) fn sys_getgid(pid: ProcessId) -> SyscallResult {
    let security = SECURITY.read();
    if let Some(ctx) = security.get_context(pid) {
        Ok(ctx.gid as i64)
    } else {
        Err(SyscallError::ESRCH)
    }
}

/// Authenticate a user and establish the login session. Restricted to processes
/// holding `LOGIN_AGENT` (the GUI greeter) — it mutates global session state and
/// drives the lockout counter. Returns the uid on success, `-EPERM`/`-EACCES` on
/// failure so the caller can distinguish "denied" from "wrong password".
pub(super) fn sys_login(pid: ProcessId, user_ptr: u64, user_len: u64, pass_ptr: u64, pass_len: u64) -> SyscallResult {
    crate::kernel::security::check_permission(pid, Capability::LOGIN_AGENT)?;
    let username = copy_string_from_user_len(pid, user_ptr, user_len, 64)?;
    let password = copy_string_from_user_len(pid, pass_ptr, pass_len, 256)?;

    // Screen lock: while a session is authenticated, only that same user can
    // sign back in. Otherwise a locked screen would let anyone with another
    // account's password take over the running session.
    if let Some(current) = crate::kernel::users::USER_MANAGER.lock().authenticated_username() {
        if current != username {
            crate::serial_println!("[auth] locked session belongs to {:?}; refusing login as {:?}", current, username);
            return Err(SyscallError::EPERM);
        }
    }

    // An account with no password (a fresh install's root) must get one first:
    // never open a session with a blank password. EAGAIN tells the greeter to
    // run its "create a password" flow (`sys_set_initial_password`).
    if crate::kernel::users::USER_MANAGER.lock().needs_password_setup(&username) {
        crate::serial_println!("[auth] {:?} has no password yet: setup required", username);
        return Err(SyscallError::EAGAIN);
    }

    let outcome = crate::kernel::users::USER_MANAGER.lock().login(&username, &password);
    match outcome {
        Ok(uid) => {
            crate::serial_println!("[auth] login ok: {} (uid={}) via pid={}", username, uid, pid);
            Ok(uid as i64)
        }
        Err(e) => {
            crate::serial_println!("[auth] login failed for {:?}: {}", username, e);
            Err(SyscallError::EACCES)
        }
    }
}

/// First-boot password setup (see `UserManager::set_initial_password`):
/// `LOGIN_AGENT`-gated, only for an account that has no password yet, and
/// persisted to `/etc/shadow` immediately.
pub(super) fn sys_set_initial_password(pid: ProcessId, user_ptr: u64, user_len: u64, pass_ptr: u64, pass_len: u64) -> SyscallResult {
    crate::kernel::security::check_permission(pid, Capability::LOGIN_AGENT)?;
    let username = copy_string_from_user_len(pid, user_ptr, user_len, 64)?;
    let password = copy_string_from_user_len(pid, pass_ptr, pass_len, 256)?;
    let res = crate::kernel::users::USER_MANAGER.lock().set_initial_password(&username, &password);
    match res {
        Ok(()) => {
            crate::kernel::users::save_to_disk();
            crate::serial_println!("[auth] initial password set for {:?} via pid={}", username, pid);
            Ok(0)
        }
        Err("password too short") => Err(SyscallError::EINVAL),
        Err(_) => Err(SyscallError::EPERM),
    }
}

/// `logout()` — end the authenticated session: terminate every process that
/// belongs to it (anything launched from `/Applications/`, plus descendants
/// such as programs a terminal started) and drop back to the unauthenticated
/// boot state. System services keep running. Gated to the login agent or the
/// display server (the shell's power menu).
pub(super) fn sys_logout(pid: ProcessId) -> SyscallResult {
    use crate::kernel::security::has_capability;
    if !has_capability(pid, Capability::LOGIN_AGENT) && !has_capability(pid, Capability::DISPLAY_SERVER) {
        return Err(SyscallError::EPERM);
    }
    let victims: alloc::vec::Vec<ProcessId> = {
        let procs = crate::kernel::scheduler::SCHEDULER.lock().list_processes();
        let is_app = |p: ProcessId| procs.iter().any(|q| q.pid == p && q.name.starts_with("/Applications/"));
        procs
            .iter()
            .filter(|p| p.pid > 1 && p.pid != pid && p.state != crate::kernel::scheduler::ProcessState::Terminated)
            .filter(|p| {
                // In the session if it, or any ancestor, is an /Applications/ app.
                let mut cur = Some(p.pid);
                let mut hops = 0;
                while let Some(c) = cur {
                    if is_app(c) {
                        return true;
                    }
                    cur = procs.iter().find(|q| q.pid == c).and_then(|q| q.parent_pid);
                    hops += 1;
                    if hops > 64 {
                        break;
                    }
                }
                false
            })
            .map(|p| p.pid)
            .collect()
    };
    for v in &victims {
        let _ = crate::kernel::scheduler::terminate_process_with_exit(*v, -15);
    }
    crate::kernel::users::USER_MANAGER.lock().end_session();
    crate::serial_println!("[auth] logout by pid={}: ended {} session process(es)", pid, victims.len());
    Ok(victims.len() as i64)
}

/// Read-only query of the current login session. Fills a `SysSessionInfo`
/// (has_session, uid, gid, privilege, username). Ungated — anyone may ask who
/// is logged in (the compositor uses this to decide whether to show the greeter).
pub(super) fn sys_session_info(pid: ProcessId, out_ptr: u64) -> SyscallResult {
    let mut info = SysSessionInfo {
        has_session: 0,
        uid: 0,
        gid: 0,
        privilege: 0,
        username: [0; 32],
    };
    {
        // `has_session` reports interactive *authentication*, not merely the
        // existence of the boot-time root session — so the greeter is shown until a
        // real login succeeds. uid/username still reflect the current session.
        let mgr = crate::kernel::users::USER_MANAGER.lock();
        info.has_session = if crate::kernel::users::is_authenticated() { 1 } else { 0 };
        if let Some(s) = mgr.current_session() {
            info.uid = s.uid;
            info.gid = mgr.get_user_by_uid(s.uid).map(|u| u.primary_gid).unwrap_or(0);
            info.privilege = s.privilege as u32;
            fill_fixed(&mut info.username, s.username.as_bytes());
        }
    }
    copy_object_to_user(pid, out_ptr, &info)?;
    Ok(0)
}

/// Enumerate login accounts for the greeter's user selector. Writes up to
/// `max_entries` fixed 36-byte records — `uid` (u32, little-endian) followed by a
/// 32-byte NUL-padded username — into `out_ptr`, and returns the count. Locked
/// accounts are skipped. Gated by `LOGIN_AGENT` (only the greeter needs it); it
/// exposes names + uids, never password material.
pub(super) fn sys_list_users(pid: ProcessId, out_ptr: u64, max_entries: u64) -> SyscallResult {
    crate::kernel::security::check_permission(pid, Capability::LOGIN_AGENT)?;
    const REC: usize = 36; // u32 uid + [u8;32] name
    let max = (max_entries as usize).min(64);
    if max == 0 {
        return Ok(0);
    }
    validate_user_range(pid, out_ptr, max * REC, true)?;

    let mut bytes = alloc::vec::Vec::new();
    {
        let mgr = crate::kernel::users::USER_MANAGER.lock();
        for u in mgr.list_users().iter().filter(|u| !u.locked).take(max) {
            bytes.extend_from_slice(&u.uid.to_le_bytes());
            let mut name = [0u8; 32];
            fill_fixed(&mut name, u.username.as_bytes());
            bytes.extend_from_slice(&name);
        }
    }
    copy_to_user(pid, out_ptr, &bytes)?;
    Ok((bytes.len() / REC) as i64)
}

/// Power control for the greeter: `action` 0 = shut down, 1 = reboot. Gated by
/// `SYS_SHUTDOWN`. Does not return on success (the machine resets or powers off).
pub(super) fn sys_power(pid: ProcessId, action: u64) -> SyscallResult {
    crate::kernel::security::check_permission(pid, Capability::SYS_SHUTDOWN)?;
    // Both paths sync the filesystems first, then use ACPI (FADT) with
    // legacy/emulator fallbacks — see kernel::power. (Logged once by
    // shutdown_step, not on every SYS_RETRY re-run.)
    if action > 1 {
        return Err(SyscallError::EINVAL);
    }
    // Orderly shutdown first: SIGTERM user processes, stop services in reverse
    // dependency order and wait (cooperatively, re-running this syscall every
    // tick) up to the grace period, then SIGKILL the rest — see
    // kernel::power::shutdown_step. Only then sync + power off / reset.
    if !crate::kernel::power::shutdown_step(pid, action == 1) {
        return Ok(super::SYS_RETRY);
    }
    match action {
        1 => crate::kernel::power::reboot(),
        _ => crate::kernel::power::poweroff(),
    }
}

/// Copy little-endian u32 words to user space, truncated to `len` bytes.
fn copy_words_out(pid: ProcessId, out_ptr: u64, len: u64, words: &[u32]) -> SyscallResult {
    let mut bytes = alloc::vec::Vec::with_capacity(words.len() * 4);
    for w in words {
        bytes.extend_from_slice(&w.to_le_bytes());
    }
    let n = (len as usize).min(bytes.len());
    if n == 0 {
        return Ok(0);
    }
    copy_to_user(pid, out_ptr, &bytes[..n])?;
    Ok(n as i64)
}

/// `boot_info(out_ptr, len)` — boot configuration / safe-mode status
/// (`kernel::bootcfg::info_words`). Read-only, ungated.
pub(super) fn sys_boot_info(pid: ProcessId, out_ptr: u64, len: u64) -> SyscallResult {
    copy_words_out(pid, out_ptr, len, &crate::kernel::bootcfg::info_words())
}

/// `acpi_info(out_ptr, len)` — ACPI table summary
/// (`kernel::acpi::summary_words`). Read-only, ungated.
pub(super) fn sys_acpi_info(pid: ProcessId, out_ptr: u64, len: u64) -> SyscallResult {
    copy_words_out(pid, out_ptr, len, &crate::kernel::acpi::summary_words())
}

/// Enumerate the service registry for the task manager. Writes fixed 48-byte
/// `SvcInfo` records (pid u64, state u32, autostart u32, name[32]) up to
/// `max_entries`, returns the count. Read-only; ungated.
pub(super) fn sys_svc_list(pid: ProcessId, out_ptr: u64, max_entries: u64) -> SyscallResult {
    const REC: usize = 48;
    let max = (max_entries as usize).min(64);
    let services = crate::kernel::serviced::SERVICE_DAEMON.lock();
    let list = services.list();
    let mut bytes: alloc::vec::Vec<u8> = alloc::vec::Vec::new();
    for rec in list.iter().take(max) {
        use crate::kernel::serviced::ServiceState::*;
        let state: u32 = match rec.state {
            Stopped => 0, Starting => 1, Running => 2, Stopping => 3, Failed => 4, Disabled => 5,
        };
        bytes.extend_from_slice(&(rec.pid.unwrap_or(0)).to_le_bytes());
        bytes.extend_from_slice(&state.to_le_bytes());
        bytes.extend_from_slice(&(rec.autostart as u32).to_le_bytes());
        let mut name = [0u8; 32];
        fill_fixed(&mut name, rec.name.as_bytes());
        bytes.extend_from_slice(&name);
    }
    drop(services);
    if !bytes.is_empty() {
        copy_to_user(pid, out_ptr, &bytes)?;
    }
    Ok((bytes.len() / REC) as i64)
}

/// Control a service by name. `action`: 0=stop 1=start 2=restart. Gated by
/// `PROC_KILL` (admin/root) — stopping a service is as privileged as killing it.
pub(super) fn sys_svc_ctl(pid: ProcessId, action: u64, name_ptr: u64, name_len: u64) -> SyscallResult {
    crate::kernel::security::check_permission(pid, Capability::PROC_KILL)?;
    let name = copy_string_from_user_len(pid, name_ptr, name_len, 64)?;
    let mut services = crate::kernel::serviced::SERVICE_DAEMON.lock();
    let res = match action {
        0 => services.stop(&name).map(|_| ()),
        1 => services.start(&name).map(|_| ()),
        2 => services.restart(&name).map(|_| ()),
        _ => return Err(SyscallError::EINVAL),
    };
    match res {
        Ok(()) => Ok(0),
        Err(_) => Err(SyscallError::EIO),
    }
}


/// Change the process's real/effective/saved UID. Requires the `SYS_SETUID`
/// capability (or an already-privileged context). Dropping to a non-zero UID
/// also drops the privileged flag so a de-escalated process cannot regain root.
pub(super) fn sys_setuid(pid: ProcessId, uid: u32) -> SyscallResult {
    crate::kernel::security::check_permission(pid, Capability::SYS_SETUID)?;
    let mut sec = SECURITY.write();
    let ctx = sec.get_context_mut(pid).ok_or(SyscallError::ESRCH)?;
    // setuid here exists for privilege de-escalation, which is one-way. A
    // non-privileged process may only RAISE its numeric uid (drop authority);
    // escalating to a lower/more-powerful uid (notably 0) is rejected unless the
    // context is already privileged. Otherwise an Admin-role app that holds
    // SYS_SETUID could `setuid(0)` and inherit the pervasive `uid == 0`
    // filesystem/process-recon bypasses without ever being root.
    if uid < ctx.uid && !ctx.privileged {
        return Err(SyscallError::EPERM);
    }
    ctx.uid = uid;
    ctx.euid = uid;
    ctx.suid = uid;
    // Privilege follows UID 0; de-escalation is one-way for this process.
    ctx.privileged = uid == 0 && ctx.privileged;
    Ok(0)
}

/// Change the process's real/effective GID. Gated by the same capability as
/// `setuid` (there is no separate setgid capability in this model).
pub(super) fn sys_setgid(pid: ProcessId, gid: u32) -> SyscallResult {
    crate::kernel::security::check_permission(pid, Capability::SYS_SETUID)?;
    let mut sec = SECURITY.write();
    let ctx = sec.get_context_mut(pid).ok_or(SyscallError::ESRCH)?;
    ctx.gid = gid;
    ctx.egid = gid;
    Ok(0)
}

pub(super) fn sys_procinfo(pid: ProcessId, index: u64, out_ptr: u64) -> SyscallResult {
    // 8.5: process-metadata visibility. A non-root caller sees its OWN user's
    // processes plus the public **system services** (under /system or /services —
    // e.g. the compositor, which every GUI client must discover by name), but NOT
    // other users' ordinary apps (no reconnaissance of their pids/names/state).
    // Two callers see the FULL table: root (uid 0), and the **display server**
    // (DISPLAY_SERVER) — the compositor/window manager legitimately enumerates
    // every windowed process to reap windows whose process has exited
    // (`reap_dead_externals`); without this it would hide live `/apps/*` from the
    // compositor and it would wrongly tear their windows down. Indices are into
    // the *visible* list, so hidden entries are truly invisible.
    let caller_uid = super::process_uid(pid);
    let see_all = caller_uid == 0
        || crate::kernel::security::has_capability(pid, Capability::DISPLAY_SERVER);
    // Clone the process list and RELEASE the scheduler lock immediately — the
    // resident-memory page-table walk below must never run with that lock held.
    let procs = crate::kernel::scheduler::SCHEDULER.lock().list_processes();
    // Cheap metadata (no memory walk); carry each entry's PML4 so we can compute
    // resident memory for just the one we return. `into_iter().map` runs lock-free.
    // Zombies (Terminated, awaiting their parent's wait()) are hidden: clients
    // such as the compositor treat "listed by procinfo" as "alive" (B-2).
    let visible: alloc::vec::Vec<(SysProcInfo, u64)> = procs
        .into_iter()
        .filter(|p| p.state != crate::kernel::scheduler::ProcessState::Terminated)
        .map(|p| {
            let pml4 = p.page_table_phys;
            (proc_info_from_process(p), pml4)
        })
        .filter(|(info, _)| see_all || info.uid == caller_uid || is_system_service(&info.name))
        .collect();
    match visible.get(index as usize) {
        Some((info, pml4)) => {
            let mut info = *info;
            // Resident private memory from the RSS accounting (O(1)). Only the
            // first query of a not-yet-seeded process walks its page tables
            // (then seeds the counter). Walking on EVERY call made procinfo —
            // which the compositor calls for every process each frame to reap
            // dead windows — eat the single CPU and starve fsd at boot.
            if *pml4 != 0 {
                info.mem_kb = crate::kernel::memory::resident_pages(x86_64::PhysAddr::new(*pml4)) * 4;
            }
            copy_object_to_user(pid, out_ptr, &info)?;
            Ok(1)
        }
        None => Ok(0),
    }
}

/// sys_spawn(path_ptr, path_len) – load an ELF from the VFS and create a NEW
/// process **without** terminating the caller (unlike exec). Returns the new
/// pid. This is what the compositor uses to launch GUI apps from the dock.
pub(super) fn sys_spawn(pid: ProcessId, path_ptr: u64, path_len: u64) -> SyscallResult {
    let raw_path = copy_string_from_user_len(pid, path_ptr, path_len, MAX_PATH_LEN)?;
    let path = resolve_path(pid, &raw_path);

    crate::kernel::security::check_permission(pid, Capability::FS_EXEC)?;
    crate::kernel::security::check_permission(pid, Capability::PROC_CREATE)?;
    // RBAC app-permission gate: launching a `/apps/*` program in a logged-in
    // session requires the user's role to meet the app's minimum role (e.g.
    // settings requires Admin). Pre-login (no session) and non-/apps spawns are
    // unaffected; root satisfies any requirement.
    if path.starts_with("/Applications/") {
        if let Some((_, _, role)) = crate::kernel::users::authenticated_identity() {
            let need = crate::kernel::security::app_min_role(&path);
            if role < need {
                crate::serial_println!(
                    "[rbac] deny spawn {}: role {} < required {}",
                    path, role.as_str(), need.as_str()
                );
                return Err(SyscallError::EPERM);
            }
        }
    }
    sandbox_check(pid, &path, false)?;

    // Read the executable. Binaries on fsd-served subtrees (e.g. /Applications once
    // pivoted) are streamed from the Ring-3 fsd in chunks, accumulated across
    // SYS_RETRY — this is exec-from-fsd, what lets the loader launch a binary that
    // isn't in the resident boot-fs. The in-VFS exec-permission check is skipped for
    // fsd paths (fsd has no per-file unix owner; the FS_EXEC capability gate above
    // and signed-exec in create_process still apply).
    let data = if super::fs::fsd_serves(&path) {
        match super::fs::fsd_read_file_full(pid, &path)? {
            Some(bytes) => bytes,
            None => return Ok(super::SYS_RETRY),
        }
    } else {
        crate::kernel::executor::check_exec_permission_for(pid, &path)
            .map_err(|_| SyscallError::EACCES)?;
        let fs = FILESYSTEM.lock();
        fs.read_file(&path).map_err(fs_error_to_syscall)?.to_vec()
    };
    if !crate::kernel::elf::is_elf(&data) {
        return Err(SyscallError::ENOEXEC);
    }

    match crate::kernel::elf::create_process_env(
        &path,
        &data,
        // argv[0] is the program itself (added by create_process); a plain
        // spawn has no further arguments. (Passing the path again gave every
        // app an argv[1] = its own path — Notepad opened its own binary.)
        alloc::vec![],
        &super::env_entries_of(pid),
    ) {
        Ok(new_pid) => {
            inherit_process_cwd(pid, new_pid);
            super::env_inherit(pid, new_pid);
            // The child inherits the *caller's* identity + capability set — never
            // root by default. (Previously this hardcoded uid/gid 0, so any process
            // that could spawn silently gained a root-context child.)
            crate::kernel::security::SECURITY.write().register_inherited(pid, new_pid, &path);
            crate::serial_println!("[syscall] spawn: pid={} launched {} as pid={}", pid, path, new_pid);
            Ok(new_pid as i64)
        }
        Err(_) => Err(SyscallError::ENOEXEC),
    }
}

/// sys_fork() — duplicate the calling process (R5-P1). The child is an eager copy
/// of the parent (same memory contents, registers, identity, caps, open files, cwd);
/// it returns 0, the parent receives the child pid. Gated by `PROC_CREATE` like the
/// other process-creation paths.
pub(super) fn sys_fork(pid: ProcessId) -> SyscallResult {
    crate::kernel::security::check_permission(pid, Capability::PROC_CREATE)?;
    // The child is cloned from the process's MAIN-thread context; forking from a
    // secondary thread would resume the child at the wrong place. Refuse it
    // (spawn/exec are the supported way to start a program from a thread).
    if super::thread::caller_tid(pid) != pid {
        return Err(SyscallError::EINVAL);
    }
    match crate::kernel::elf::fork_process(pid) {
        Ok(child) => {
            inherit_process_cwd(pid, child);
            super::env_inherit(pid, child);
            crate::serial_println!("[syscall] fork: pid={} -> child={}", pid, child);
            Ok(child as i64)
        }
        Err(_) => Err(SyscallError::ENOMEM),
    }
}

pub(super) fn sys_debug_print(pid: ProcessId, msg_ptr: u64, len: u64) -> SyscallResult {
    let bytes = copy_from_user(pid, msg_ptr, len as usize, 256)?;
    let text = core::str::from_utf8(&bytes).unwrap_or("<bad utf8>");
    crate::serial_println!("[dbg] {}", text);
    Ok(0)
}

/// sys_exec(path_ptr, path_len, _flags) – replace the calling process image IN
/// PLACE with the ELF at `path` (VFS or fsd-served): same pid, credentials, cwd,
/// environment and fds (minus close-on-exec). argv = [path]; `SYS_EXECVE` takes
/// a full argv + environment. See `syscall::env::exec_in_place`.
pub(super) fn sys_exec(pid: ProcessId, path_ptr: u64, path_len: u64, _flags: u64) -> SyscallResult {
    let raw_path = copy_string_from_user_len(pid, path_ptr, path_len, MAX_PATH_LEN)?;
    crate::serial_println!("[syscall] exec: pid={} path={}", pid, raw_path);
    super::env::sys_exec_path(pid, raw_path)
}
