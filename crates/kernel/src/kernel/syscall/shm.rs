//! Shared-memory syscalls.
//!
//! Hands out anonymous shared segments and maps them into a process's address
//! space; the GUI uses this for window surfaces (the compositor and a client both
//! map the same segment so pixels never cross IPC). Gated by `MEM_ALLOC`. The
//! kernel `shm` registry owns the segment table and refcounts; these wrappers just
//! validate the caller and marshal the `SysShmMap` result.

use crate::kernel::scheduler::ProcessId;
use crate::kernel::security::{check_permission, Capability};

use super::abi::{SyscallError, SyscallResult};
use super::copy::copy_object_to_user;

// Wire layout now lives in the shared ABI crate (single source of truth).
use mikro_abi::ShmMap as SysShmMap;

/// Create a shared-memory segment of `size` bytes, owned by the caller. Returns
/// its id (≥ 1). Enforces the per-process SHM quota (2.7).
pub(super) fn sys_shm_create(pid: ProcessId, size: u64) -> SyscallResult {
    check_permission(pid, Capability::MEM_ALLOC)?;
    match crate::kernel::shm::SHM_REGISTRY.lock().create(size as usize, pid) {
        Ok(id) => Ok(id as i64),
        Err(crate::kernel::shm::ShmError::TooLarge) => Err(SyscallError::EINVAL),
        Err(crate::kernel::shm::ShmError::Quota) => Err(SyscallError::EDQUOT),
        Err(_) => Err(SyscallError::ENOMEM),
    }
}

/// Map shared-memory segment `id` into the caller, writing a `SysShmMap` to
/// `out_ptr`. Idempotent per process.
///
/// ACL (2.6): only the segment's **owner** (creator) or the **display server**
/// (the compositor, which holds `DISPLAY_SERVER` and brokers every client's
/// window surface) may attach. This stops a process from mapping another's SHM by
/// guessing its id.
///
/// `for_pid` (0 = unused): the display server attaches client surfaces on a
/// client's behalf, so it passes the requesting client's pid and the kernel
/// requires that client to own the segment. Without this the compositor is a
/// confused deputy — any client could name ANOTHER client's segment id in a
/// window REGISTER and have the broker map (and display) it.
pub(super) fn sys_shm_attach(pid: ProcessId, id: u64, out_ptr: u64, for_pid: u64) -> SyscallResult {
    check_permission(pid, Capability::MEM_ALLOC)?;
    match crate::kernel::shm::SHM_REGISTRY.lock().owner_of(id) {
        None => return Err(SyscallError::EINVAL),
        Some(owner) => {
            if for_pid != 0 && owner != for_pid {
                return Err(SyscallError::EPERM);
            }
            // Non-auditing predicate: a client attaching its OWN segment lacks
            // DISPLAY_SERVER, and that's not a denial worth auditing.
            // R3-P2: capability authz — holding a ShmSeg handle to this segment
            // (granted by the owner via handle transfer) authorizes the attach,
            // independent of the owner/display-server role checks.
            if owner != pid
                && !crate::kernel::security::has_capability(pid, Capability::DISPLAY_SERVER)
                && !crate::kernel::handles::holds_shm(pid, id as u32)
            {
                return Err(SyscallError::EPERM);
            }
        }
    }
    let pml4_phys = {
        let pm = crate::kernel::process::PROCESS_MANAGER.lock();
        pm.get_process(pid).map(|p| p.page_table_phys).ok_or(SyscallError::ESRCH)?
    };
    if pml4_phys == 0 {
        return Err(SyscallError::EFAULT);
    }
    let (va, size) = match crate::kernel::shm::SHM_REGISTRY.lock().attach(id, pid, pml4_phys) {
        Ok(t) => t,
        Err(crate::kernel::shm::ShmError::NotFound) => return Err(SyscallError::EINVAL),
        Err(_) => return Err(SyscallError::ENOMEM),
    };
    let info = SysShmMap { ptr: va, id, size: size as u64 };
    copy_object_to_user(pid, out_ptr, &info)?;
    Ok(0)
}

/// Unmap shared-memory segment `id` from the caller.
pub(super) fn sys_shm_detach(pid: ProcessId, id: u64) -> SyscallResult {
    let pml4_phys = {
        let pm = crate::kernel::process::PROCESS_MANAGER.lock();
        pm.get_process(pid).map(|p| p.page_table_phys).ok_or(SyscallError::ESRCH)?
    };
    let _ = crate::kernel::shm::SHM_REGISTRY.lock().detach(id, pid, pml4_phys);
    Ok(0)
}
