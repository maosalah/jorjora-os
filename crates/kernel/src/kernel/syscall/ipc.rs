//! IPC syscalls: message passing.
//!
//! `msgsend`/`msgrecv` copy a small payload through the kernel `ipc` mailbox
//! registry (capability-gated by `IPC_SEND`/`IPC_RECV`). Shared memory lives in
//! the sibling `shm` module.

use crate::kernel::scheduler::ProcessId;
use crate::kernel::security::{check_permission, Capability};

use super::abi::{SyscallError, SyscallResult};
use super::copy::{copy_from_user, copy_to_user};

/// Authorize `pid` to send to mailbox `dst` by pid (the `msgsend` path): the
/// IPC_SEND capability, the destination ACL, and a live destination.
fn check_send_to_pid(pid: ProcessId, dst: ProcessId) -> Result<(), SyscallError> {
    check_permission(pid, Capability::IPC_SEND)?;
    // IPC destination ACL (3.2): a process may message `dest` only if it is
    // messaging itself, shares dest's uid, dest is the public display server (the
    // compositor — every GUI client talks to it), or the sender is root. Stops an
    // untrusted app from spamming/probing arbitrary service mailboxes while
    // keeping the client↔compositor window protocol working.
    if dst != pid {
        use crate::kernel::security::{has_capability, Capability as Cap};
        let su = super::process_uid(pid);
        let allowed = su == 0                                   // root sends anywhere
            || su == super::process_uid(dst)                   // same user
            || has_capability(dst, Cap::DISPLAY_SERVER)        // dest is the public display service
            || has_capability(pid, Cap::DISPLAY_SERVER)        // sender is the display service replying to a client
            // R3-P2: capability authz — holding an endpoint handle to `dst` (obtained
            // via the service registry or a handle transfer) authorizes the send,
            // independent of role. Lets services be reached by name+handle rather than
            // by the hardcoded display-server role check.
            || crate::kernel::handles::holds_endpoint(pid, dst);
        if !allowed {
            return Err(SyscallError::EPERM);
        }
    }
    // The destination must be a LIVE process. `send_direct` lazily creates a
    // mailbox for any receiver pid, so without this check a sender could spray
    // messages at dead/never-existent pids — each spawning an un-drained mailbox
    // (kernel-heap DoS) — or pre-seed a mailbox for a pid number a future process
    // will be assigned, delivering it attacker-chosen messages on startup.
    // Checked AFTER the ACL so an unauthorized sender can't use it to probe which
    // pids are alive (it still only ever sees EPERM).
    if !is_alive(dst) {
        return Err(SyscallError::ESRCH);
    }
    Ok(())
}

/// Is `pid` a live (present, non-Terminated) process?
fn is_alive(pid: ProcessId) -> bool {
    use crate::kernel::process::{ProcessState, PROCESS_MANAGER};
    PROCESS_MANAGER
        .lock()
        .get_process(pid)
        .map_or(false, |p| p.state != ProcessState::Terminated)
}

/// Queue `data` in `dst`'s mailbox and wake it if it is parked in a receive.
fn deliver(pid: ProcessId, dst: ProcessId, data: alloc::vec::Vec<u8>) -> Result<(), SyscallError> {
    let msg = crate::kernel::ipc::Message::new(pid, dst, crate::kernel::ipc::MessageType::Request, data);
    match crate::kernel::ipc::IPC_MANAGER.lock().send_direct(msg) {
        Ok(()) => {
            // Event-driven delivery: if the receiver is parked in msgrecv_timeout,
            // wake it now (sub-tick) instead of letting it wait for its retry tick.
            crate::kernel::scheduler::wake_msg_waiter(dst);
            Ok(())
        }
        Err(crate::kernel::ipc::IpcError::QueueFull) => Err(SyscallError::EAGAIN),
        Err(crate::kernel::ipc::IpcError::MessageTooLarge) => Err(SyscallError::EINVAL),
        Err(_) => Err(SyscallError::EIO),
    }
}

/// Send a message to another process's mailbox.
/// `dest` = receiver pid, `buf`/`len` = payload (copied from user, ≤ 4 KiB).
/// Requires IPC_SEND. Returns bytes sent, or EAGAIN if the receiver's mailbox
/// is full, EINVAL if too large.
pub(super) fn sys_msgsend(pid: ProcessId, dest: u64, buf: u64, len: u64) -> SyscallResult {
    let dst = dest as ProcessId;
    check_send_to_pid(pid, dst)?;
    if len as usize > crate::kernel::ipc::MAX_MESSAGE_SIZE {
        return Err(SyscallError::EINVAL);
    }
    let data = copy_from_user(pid, buf, len as usize, crate::kernel::ipc::MAX_MESSAGE_SIZE)?;
    let n = data.len();
    deliver(pid, dst, data)?;
    Ok(n as i64)
}

/// Deliver one mailbox message to `buf` (≤ `len`), writing the sender pid to
/// `from_ptr` if non-zero. Returns `Some(full_len)` on delivery, `None` if empty.
///
/// B-6: the message is only consumed once the copy-out has succeeded — if writing
/// to user memory faults, it goes back to the front of the mailbox and the call
/// fails with EFAULT, so a bad buffer never silently drops a message. Truncation
/// is reported honestly: the return value is the message's FULL length; when it
/// exceeds `len` only the first `len` bytes were copied and the rest is discarded
/// (callers detect this as `ret > len`).
fn try_deliver(pid: ProcessId, buf: u64, len: u64, from_ptr: u64) -> Result<Option<i64>, SyscallError> {
    let msg = match crate::kernel::ipc::IPC_MANAGER.lock().receive(pid) {
        Some(m) => m,
        None => return Ok(None),
    };
    let n = core::cmp::min(len as usize, msg.data.len());
    let copied = (|| {
        if n > 0 {
            copy_to_user(pid, buf, &msg.data[..n])?;
        }
        if from_ptr != 0 {
            let sender = msg.sender as u64;
            copy_to_user(pid, from_ptr, &sender.to_ne_bytes())?;
        }
        Ok::<(), SyscallError>(())
    })();
    if let Err(e) = copied {
        // Put it back (peek-then-pop semantics): the next receive gets it again.
        crate::kernel::ipc::IPC_MANAGER.lock().requeue_front(pid, msg);
        return Err(e);
    }
    Ok(Some(msg.data.len() as i64))
}

/// Receive one message from the caller's mailbox into `buf` (≤ `len` bytes).
/// If `from_ptr` is non-zero, the sender pid is written there (u64).
/// Requires IPC_RECV. Returns the message's full length (> `len` ⇒ truncated, see
/// `try_deliver`), EAGAIN if the mailbox is empty (non-blocking), or EFAULT if
/// the copy-out failed (the message stays queued).
pub(super) fn sys_msgrecv(pid: ProcessId, buf: u64, len: u64, from_ptr: u64) -> SyscallResult {
    check_permission(pid, Capability::IPC_RECV)?;
    match try_deliver(pid, buf, len, from_ptr)? {
        Some(n) => Ok(n),
        None => Err(SyscallError::EAGAIN),
    }
}

/// Blocking receive with a `timeout` in ticks (0 = non-blocking, identical to
/// `sys_msgrecv`). On an empty mailbox the caller is parked on the cooperative
/// retry path (SYS_RETRY → sleep one tick → re-run); a matching `msgsend` wakes
/// it immediately. The deadline (stored on the Process) is the safety net so the
/// call always returns even if no message ever arrives — no permanent block.
pub(super) fn sys_msgrecv_timeout(pid: ProcessId, buf: u64, len: u64, from_ptr: u64, timeout: u64) -> SyscallResult {
    check_permission(pid, Capability::IPC_RECV)?;
    // A message already waiting → deliver and clear any pending wait.
    if let Some(n) = try_deliver(pid, buf, len, from_ptr)? {
        crate::kernel::process::PROCESS_MANAGER.lock().clear_msg_deadline(pid);
        return Ok(n);
    }
    if timeout == 0 {
        return Err(SyscallError::EAGAIN); // non-blocking, mailbox empty
    }
    let now = crate::kernel::interrupts::get_ticks();
    let mut pm = crate::kernel::process::PROCESS_MANAGER.lock();
    let deadline = pm.msg_deadline(pid);
    if deadline == 0 {
        // First attempt: arm the deadline and park (retry path sleeps + re-runs).
        pm.set_msg_deadline(pid, now.saturating_add(timeout.max(1)));
    } else if now >= deadline {
        // Timed out with no message.
        pm.clear_msg_deadline(pid);
        return Err(SyscallError::EAGAIN);
    }
    drop(pm);
    Ok(super::SYS_RETRY)
}

// ── Synchronous call/reply (msg_call / msg_reply) ────────────────────────────
//
// `msg_call` = send a request + block until the matching reply. The kernel tags
// each call with a fresh **call id** (global counter, never 0) and delivers the
// request to the callee as an ORDINARY mailbox message whose first
// `MSG_CALL_HDR_LEN` (16) bytes are a header — `MSG_CALL_MAGIC` (u64 LE) then the
// call id (u64 LE) — followed by the request payload. The callee reads it with
// msgrecv (which also yields the caller's pid) and answers with
// `msg_reply(caller_pid, call_id, ...)`. Replies never touch the caller's mailbox:
// the payload is parked on the caller's PCB (`Process::call`), so a call's reply
// can't be confused with, or reordered among, ordinary async messages, and only
// the process the request went to can answer it (once).

use mikro_abi::{MSG_CALL_HANDLE, MSG_CALL_HDR_LEN, MSG_CALL_MAGIC};

/// Next msg_call correlation id.
static NEXT_CALL_ID: core::sync::atomic::AtomicU64 = core::sync::atomic::AtomicU64::new(1);

/// Clear `pid`'s in-flight call, returning it.
fn take_call(pid: ProcessId) -> Option<crate::kernel::process::PendingCall> {
    crate::kernel::process::PROCESS_MANAGER
        .lock()
        .get_process_mut(pid)
        .and_then(|p| p.call.take())
}

/// `msg_call(dest, req_buf, req_len, reply_buf, reply_cap, timeout_ticks)`.
///
/// `dest` is a pid (authorized like `msgsend`), or an endpoint handle when
/// `MSG_CALL_HANDLE` (bit 63) is set (authorized like `msg_send_h`). Blocks (on
/// the SYS_RETRY path, woken early by the reply) until the reply arrives, the
/// callee dies (ECONNRESET), or `timeout_ticks` elapse (ETIMEDOUT; 0 = no
/// timeout). Returns the reply's FULL length; only `min(len, reply_cap)` bytes
/// are copied, so `ret > reply_cap` means it was truncated.
pub(super) fn sys_msg_call(
    pid: ProcessId,
    dest: u64,
    req_buf: u64,
    req_len: u64,
    reply_buf: u64,
    reply_cap: u64,
    timeout: u64,
) -> SyscallResult {
    let now = crate::kernel::interrupts::get_ticks();

    // Re-run of a call already in flight (we are on the SYS_RETRY path).
    let inflight = crate::kernel::process::PROCESS_MANAGER
        .lock()
        .get_process(pid)
        .and_then(|p| p.call.as_ref().map(|c| (c.callee, c.deadline, c.reply.is_some())));
    if let Some((callee, deadline, replied)) = inflight {
        if replied {
            let reply = take_call(pid).and_then(|c| c.reply).unwrap_or_default();
            let n = core::cmp::min(reply_cap as usize, reply.len());
            if n > 0 {
                // The reply buffer was validated when the call started; a failure
                // here (caller unmapped it meanwhile) loses the reply → EFAULT.
                copy_to_user(pid, reply_buf, &reply[..n])?;
            }
            return Ok(reply.len() as i64);
        }
        if deadline != 0 && now >= deadline {
            take_call(pid);
            return Err(SyscallError::ETIMEDOUT);
        }
        if !is_alive(callee) {
            take_call(pid);
            return Err(SyscallError::ECONNRESET);
        }
        return Ok(super::SYS_RETRY);
    }

    // Fresh call: authorize + resolve the destination.
    let target = if dest & MSG_CALL_HANDLE != 0 {
        check_permission(pid, Capability::IPC_SEND)?;
        match crate::kernel::handles::resolve(pid, dest & !MSG_CALL_HANDLE) {
            Some(crate::kernel::handles::HandleObject::Endpoint(t)) => t,
            _ => return Err(SyscallError::EINVAL),
        }
    } else {
        dest as ProcessId
    };
    if target == pid {
        return Err(SyscallError::EINVAL); // a self-call could never be answered
    }
    if dest & MSG_CALL_HANDLE != 0 {
        if !is_alive(target) {
            return Err(SyscallError::ESRCH);
        }
    } else {
        check_send_to_pid(pid, target)?;
    }
    if req_len as usize > crate::kernel::ipc::MAX_MESSAGE_SIZE - MSG_CALL_HDR_LEN {
        return Err(SyscallError::EMSGSIZE);
    }
    // Validate the reply buffer now, so a bad pointer fails before the callee
    // does any work rather than discarding its reply afterwards.
    super::copy::validate_user_range(pid, reply_buf, reply_cap as usize, true)?;
    let payload = copy_from_user(pid, req_buf, req_len as usize, crate::kernel::ipc::MAX_MESSAGE_SIZE)?;

    let id = NEXT_CALL_ID.fetch_add(1, core::sync::atomic::Ordering::Relaxed);
    let mut data = alloc::vec::Vec::with_capacity(MSG_CALL_HDR_LEN + payload.len());
    data.extend_from_slice(&MSG_CALL_MAGIC.to_le_bytes());
    data.extend_from_slice(&id.to_le_bytes());
    data.extend_from_slice(&payload);

    // Arm the call BEFORE delivering, so a reply racing in from another CPU finds it.
    {
        let mut pm = crate::kernel::process::PROCESS_MANAGER.lock();
        let p = pm.get_process_mut(pid).ok_or(SyscallError::ESRCH)?;
        p.call = Some(crate::kernel::process::PendingCall {
            id,
            callee: target,
            deadline: if timeout == 0 { 0 } else { now.saturating_add(timeout) },
            reply: None,
        });
    }
    if let Err(e) = deliver(pid, target, data) {
        take_call(pid);
        return Err(e);
    }
    Ok(super::SYS_RETRY)
}

/// `msg_reply(caller_pid, call_id, buf, len)` — answer the `msg_call` with id
/// `call_id` that `caller_pid` sent to the calling process. Requires IPC_SEND.
/// Returns bytes posted; ESRCH if the caller is gone, ENOENT if it has no such
/// outstanding call addressed to us (already answered, timed out, or forged).
pub(super) fn sys_msg_reply(pid: ProcessId, caller: u64, call_id: u64, buf: u64, len: u64) -> SyscallResult {
    check_permission(pid, Capability::IPC_SEND)?;
    if len as usize > crate::kernel::ipc::MAX_MESSAGE_SIZE {
        return Err(SyscallError::EMSGSIZE);
    }
    // Copy in BEFORE taking the process-table lock (the copy path takes it too).
    let data = copy_from_user(pid, buf, len as usize, crate::kernel::ipc::MAX_MESSAGE_SIZE)?;
    let n = data.len();
    let caller = caller as ProcessId;
    {
        use crate::kernel::process::{ProcessState, PROCESS_MANAGER};
        let mut pm = PROCESS_MANAGER.lock();
        match pm.get_process_mut(caller) {
            Some(p) if p.state != ProcessState::Terminated => match p.call.as_mut() {
                Some(c) if c.id == call_id && c.callee == pid && c.reply.is_none() => c.reply = Some(data),
                _ => return Err(SyscallError::ENOENT),
            },
            _ => return Err(SyscallError::ESRCH),
        }
    }
    // The caller is parked on the retry path — hand it the reply now.
    crate::kernel::scheduler::wake_sleeper(caller);
    Ok(n as i64)
}
