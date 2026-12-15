//! Service-registry syscalls (R3-P0): register a service name, or resolve one to its
//! owning pid. Resolution is discovery only — the existing capability/ACL checks
//! still gate the IPC that follows a lookup. Registration of the well-known service
//! names, however, is gated: a name like "fs"/"net"/"display" carries de-facto
//! authority (clients route their requests to whoever holds it), so only the process
//! with the matching authority capability may publish it (anti-squatting).

use crate::kernel::scheduler::ProcessId;

use super::abi::{SyscallError, SyscallResult};
use super::copy::copy_from_user;

/// Well-known service name → the capability its ONE legitimate owner is granted
/// (via `extra_caps_for_path`), which no ordinary app holds. Registering one of
/// these names requires that capability, so a malicious app cannot start early and
/// squat "fs"/"net"/"display"/"input" to become a man-in-the-middle for every
/// client that later resolves the name. Non-reserved names stay open.
fn reserved_name_cap(name: &str) -> Option<u64> {
    use crate::kernel::security::Capability as Cap;
    match name {
        "display" => Some(Cap::DISPLAY_SERVER), // compositor
        "input" => Some(Cap::INPUT_SERVER),     // compositor
        "fs" => Some(Cap::HW_BLOCK),            // fsd (raw block device)
        "net" => Some(Cap::HW_NET),             // netd (raw NIC)
        _ => None,
    }
}

/// `svc_register(name_ptr, name_len)` — publish the caller under `name`.
pub(super) fn sys_svc_register(pid: ProcessId, name_ptr: u64, name_len: u64) -> SyscallResult {
    let bytes = copy_from_user(pid, name_ptr, name_len as usize, crate::kernel::registry::MAX_NAME_LEN)?;
    let name = core::str::from_utf8(&bytes).map_err(|_| SyscallError::EINVAL)?;
    // Reserved well-known names may be published only by the service holding the
    // matching authority capability; ordinary names are unrestricted.
    let reserved = reserved_name_cap(name);
    if let Some(required) = reserved {
        if !crate::kernel::security::has_capability(pid, required) {
            crate::serial_println!("[registry] DENY svc_register(\"{}\") by pid={} (missing authority cap)", name, pid);
            return Err(SyscallError::EPERM);
        }
    }
    crate::kernel::registry::register(pid, name, reserved.is_some()).map_err(|e| match e {
        "name taken" => SyscallError::EEXIST,
        "registry full" => SyscallError::ENFILE,
        _ => SyscallError::EINVAL,
    })?;
    // Boot milestone: the compositor publishing "display" means the desktop /
    // greeter is up — clear the failed-boot counter (kernel::bootcfg).
    if name == "display" {
        crate::kernel::bootcfg::milestone_reached("desktop (compositor registered \"display\")");
    }
    Ok(0)
}

/// `svc_lookup(name_ptr, name_len)` → owning pid, or ENOENT if no live owner.
pub(super) fn sys_svc_lookup(pid: ProcessId, name_ptr: u64, name_len: u64) -> SyscallResult {
    let bytes = copy_from_user(pid, name_ptr, name_len as usize, crate::kernel::registry::MAX_NAME_LEN)?;
    let name = core::str::from_utf8(&bytes).map_err(|_| SyscallError::EINVAL)?;
    match crate::kernel::registry::lookup(name) {
        Some(owner) => Ok(owner as i64),
        None => Err(SyscallError::ENOENT),
    }
}

use crate::kernel::handles::{self, HandleObject};

/// `svc_lookup_h(name_ptr, name_len)` → an unforgeable **endpoint handle** to the
/// service (R3-P1), installed in the caller's handle table; ENOENT if no live owner.
/// Holding the handle authorizes IPC to it (R3-P2) without knowing/guessing its pid.
pub(super) fn sys_svc_lookup_h(pid: ProcessId, name_ptr: u64, name_len: u64) -> SyscallResult {
    let bytes = copy_from_user(pid, name_ptr, name_len as usize, crate::kernel::registry::MAX_NAME_LEN)?;
    let name = core::str::from_utf8(&bytes).map_err(|_| SyscallError::EINVAL)?;
    let owner = crate::kernel::registry::lookup(name).ok_or(SyscallError::ENOENT)?;
    let h = handles::install(pid, HandleObject::Endpoint(owner));
    if h == 0 { return Err(SyscallError::ENFILE); }
    Ok(h as i64)
}

/// `msg_send_h(handle, buf, len)` — send a mailbox message to the endpoint `handle`
/// references (R3-P1 send-to-handle). Holding the handle *is* the authority, so this
/// bypasses the role-based dest ACL (capability model). The target must be alive.
pub(super) fn sys_msg_send_h(pid: ProcessId, handle: u64, buf: u64, len: u64) -> SyscallResult {
    crate::kernel::security::check_permission(pid, crate::kernel::security::Capability::IPC_SEND)?;
    let target = match handles::resolve(pid, handle) {
        Some(HandleObject::Endpoint(t)) => t,
        _ => return Err(SyscallError::EINVAL), // not an endpoint handle
    };
    {
        use crate::kernel::process::{ProcessState, PROCESS_MANAGER};
        let alive = PROCESS_MANAGER.lock().get_process(target).map_or(false, |p| p.state != ProcessState::Terminated);
        if !alive { return Err(SyscallError::ESRCH); }
    }
    if len as usize > crate::kernel::ipc::MAX_MESSAGE_SIZE {
        return Err(SyscallError::EINVAL);
    }
    let data = copy_from_user(pid, buf, len as usize, crate::kernel::ipc::MAX_MESSAGE_SIZE)?;
    let n = data.len();
    let msg = crate::kernel::ipc::Message::new(pid, target, crate::kernel::ipc::MessageType::Request, data);
    match crate::kernel::ipc::IPC_MANAGER.lock().send_direct(msg) {
        Ok(()) => {
            crate::kernel::scheduler::wake_msg_waiter(target);
            Ok(n as i64)
        }
        Err(crate::kernel::ipc::IpcError::QueueFull) => Err(SyscallError::EAGAIN),
        Err(_) => Err(SyscallError::EIO),
    }
}

/// `handle_grant(dest_handle, obj_handle)` → **handle transfer** (R3-P1): install a
/// copy of `obj_handle`'s object into the process referenced by the `dest_handle`
/// endpoint, and return the new handle id in *that* process's table. The granter then
/// tells the target the new id over a normal message. (Same kernel path whether the
/// target is another process or — for a self-test — the caller itself.)
///
/// ACL (B-7): a grant is a message to the target, so it needs exactly what
/// `msg_send_h` needs — the `IPC_SEND` capability plus an endpoint handle to a live
/// target. Grants are also quota'd per target (`MAX_GRANTED_PER_TARGET`) and per
/// granter (`MAX_GRANTED_PER_GRANTER`, EAGAIN) so nobody can fill a service's table.
pub(super) fn sys_handle_grant(pid: ProcessId, dest_handle: u64, obj_handle: u64) -> SyscallResult {
    crate::kernel::security::check_permission(pid, crate::kernel::security::Capability::IPC_SEND)?;
    let target = match handles::resolve(pid, dest_handle) {
        Some(HandleObject::Endpoint(t)) => t,
        _ => return Err(SyscallError::EINVAL),
    };
    let obj = handles::resolve(pid, obj_handle).ok_or(SyscallError::EINVAL)?;
    {
        use crate::kernel::process::{ProcessState, PROCESS_MANAGER};
        let alive = PROCESS_MANAGER.lock().get_process(target).map_or(false, |p| p.state != ProcessState::Terminated);
        if !alive { return Err(SyscallError::ESRCH); }
    }
    match handles::install_granted(target, pid, obj) {
        Ok(new_h) => Ok(new_h as i64),
        Err(handles::GrantError::GranterQuota) => Err(SyscallError::EAGAIN),
        Err(handles::GrantError::TableFull) => Err(SyscallError::ENFILE),
    }
}

/// `handle_for_shm(shm_id)` → derive a `ShmSeg` handle for a segment the caller owns
/// (R3-P1), so the owner can `handle_grant` attach-rights to another process (R3-P2
/// SHM ACL honors the handle). Only the segment's owner may mint it.
pub(super) fn sys_handle_for_shm(pid: ProcessId, shm_id: u64) -> SyscallResult {
    let id = shm_id as u32;
    match crate::kernel::shm::SHM_REGISTRY.lock().owner_of(id as u64) {
        Some(owner) if owner == pid => {}
        Some(_) => return Err(SyscallError::EPERM),
        None => return Err(SyscallError::ENOENT),
    }
    let h = handles::install(pid, HandleObject::ShmSeg(id));
    if h == 0 { return Err(SyscallError::ENFILE); }
    Ok(h as i64)
}

/// `handle_close(handle)` — drop a handle the caller holds.
pub(super) fn sys_handle_close(pid: ProcessId, handle: u64) -> SyscallResult {
    if handles::close(pid, handle) { Ok(0) } else { Err(SyscallError::EINVAL) }
}

/// `vdso_base()` → the user VA of the read-only vDSO time page (R8), or 0 if the
/// vDSO is unavailable / not mapped for this process. Confirms the page is actually
/// readable in the caller's address space before handing back the VA, so userspace
/// never dereferences an unmapped vDSO. Called once by libmikro, then cached.
pub(super) fn sys_vdso_base(pid: ProcessId) -> SyscallResult {
    if crate::kernel::vdso::phys() == 0 {
        return Ok(0);
    }
    match super::copy::validate_user_range(pid, crate::kernel::vdso::VDSO_BASE, 8, false) {
        Ok(()) => Ok(crate::kernel::vdso::VDSO_BASE as i64),
        Err(_) => Ok(0),
    }
}
