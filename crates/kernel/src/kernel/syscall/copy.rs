//! User-pointer copy + validation — the **only** module in the syscall layer
//! permitted to dereference user-controlled pointers.
//!
//! Every byte that crosses the user/kernel boundary goes through here, and every
//! access is gated by [`validate_user_range`] first: the range must lie below
//! `USER_TOP`, be mapped with the requested permission in the caller's PML4, and
//! pass the per-process protection check. Raw dereferences are wrapped in
//! `fpu::user_access_begin/end` (SMAP toggling). Keeping this isolated means the
//! per-subsystem syscall bodies never touch raw pointers — they call these
//! helpers, which return owned `Vec`/`String` or copy into validated ranges.

use alloc::string::String;
use alloc::vec::Vec;
use x86_64::{PhysAddr, VirtAddr};

use crate::kernel::scheduler::ProcessId;

use super::abi::{SyscallError, USER_TOP};

/// RAII scope for raw user-memory access (2.5). `new()` enables user access
/// (clears SMAP via `user_access_begin`); `Drop` re-disables it
/// (`user_access_end`) — even on an early return, `?`, or panic between the two,
/// so a fault path can never leave SMAP disabled (user pages kernel-writable).
struct UserAccessGuard;

impl UserAccessGuard {
    #[inline]
    fn new() -> Self {
        crate::kernel::fpu::user_access_begin();
        UserAccessGuard
    }
}

impl Drop for UserAccessGuard {
    #[inline]
    fn drop(&mut self) {
        crate::kernel::fpu::user_access_end();
    }
}

/// Copy between kernel memory and an already-validated user range with SMAP
/// lifted. A page that disappears mid-copy (a sibling thread's munmap on another
/// CPU) is caught by the page-fault fixup and reported as EFAULT.
fn raw_copy(dst: *mut u8, src: *const u8, len: usize) -> Result<(), SyscallError> {
    let _guard = UserAccessGuard::new();
    let left = unsafe { crate::kernel::memory::user_copy_raw(dst, src, len) };
    if left == 0 { Ok(()) } else { Err(SyscallError::EFAULT) }
}

pub(super) fn is_user_range(ptr: u64, len: usize) -> bool {
    if ptr == 0 {
        return false;
    }
    let Some(end) = ptr.checked_add(len as u64) else {
        return false;
    };
    end <= USER_TOP
}

pub(super) fn validate_user_range(pid: ProcessId, ptr: u64, len: usize, write: bool) -> Result<(), SyscallError> {
    if len == 0 {
        return Ok(());
    }
    if !is_user_range(ptr, len) {
        return Err(SyscallError::EFAULT);
    }

    let pml4_phys = {
        let pm = crate::kernel::process::PROCESS_MANAGER.lock();
        pm.get_process(pid)
            .map(|p| p.page_table_phys)
            .ok_or(SyscallError::ESRCH)?
    };
    if pml4_phys == 0 {
        return Err(SyscallError::EFAULT);
    }

    crate::kernel::memory::validate_user_range_in_pml4(
        PhysAddr::new(pml4_phys),
        ptr,
        len,
        write,
        false,
    )
    .map_err(|_| SyscallError::EFAULT)?;

    let Some(space) = crate::kernel::memory::protection::get_address_space(pid) else {
        return Err(SyscallError::EFAULT);
    };

    let end = ptr + len as u64 - 1;
    let mut page = ptr & !0xFFF;
    while page <= end {
        if !space.check_access(VirtAddr::new(page), write, false) {
            return Err(SyscallError::EFAULT);
        }
        page = page.saturating_add(0x1000);
        if page == 0 {
            return Err(SyscallError::EFAULT);
        }
    }

    if !space.check_access(VirtAddr::new(end), write, false) {
        return Err(SyscallError::EFAULT);
    }

    Ok(())
}

pub(super) fn copy_from_user(pid: ProcessId, ptr: u64, len: usize, max_len: usize) -> Result<Vec<u8>, SyscallError> {
    let len = len.min(max_len);
    if len == 0 {
        return Ok(Vec::new());
    }
    validate_user_range(pid, ptr, len, false)?;
    let mut out = alloc::vec![0u8; len];
    raw_copy(out.as_mut_ptr(), ptr as *const u8, len)?;
    Ok(out)
}

pub(super) fn copy_to_user(pid: ProcessId, ptr: u64, data: &[u8]) -> Result<(), SyscallError> {
    if data.is_empty() {
        return Ok(());
    }
    validate_user_range(pid, ptr, data.len(), true)?;
    raw_copy(ptr as *mut u8, data.as_ptr(), data.len())
}

pub(super) fn copy_object_to_user<T>(pid: ProcessId, ptr: u64, value: &T) -> Result<(), SyscallError> {
    let bytes = unsafe {
        core::slice::from_raw_parts(
            (value as *const T) as *const u8,
            core::mem::size_of::<T>(),
        )
    };
    copy_to_user(pid, ptr, bytes)
}

pub(super) fn copy_object_from_user<T: Copy>(pid: ProcessId, ptr: u64) -> Result<T, SyscallError> {
    if ptr == 0 {
        return Err(SyscallError::EFAULT);
    }
    validate_user_range(pid, ptr, core::mem::size_of::<T>(), false)?;
    let mut value = core::mem::MaybeUninit::<T>::uninit();
    raw_copy(value.as_mut_ptr() as *mut u8, ptr as *const u8, core::mem::size_of::<T>())?;
    unsafe { Ok(value.assume_init()) }
}

pub(super) fn copy_c_string_from_user(pid: ProcessId, ptr: u64, max_len: usize) -> Result<String, SyscallError> {
    if ptr == 0 || ptr >= USER_TOP {
        return Err(SyscallError::EFAULT);
    }

    // Validate ONE page at a time, then scan bytes within that already-validated
    // span, instead of doing a full page-table walk + lock acquisition per byte. A
    // long unterminated string previously forced `max_len` (MAX_PATH_LEN) full
    // validations — cheap user-triggered kernel work / lock contention on the hot
    // open/stat/exec paths. Now it is one validation per 4 KiB touched.
    let mut bytes = Vec::new();
    let mut buf = alloc::vec![0u8; 0x1000];
    let mut i: usize = 0;
    while i < max_len {
        let addr = ptr + i as u64;
        // Bytes remaining until the next page boundary (validate exactly this span).
        let page_left = 0x1000 - (addr & 0xFFF) as usize;
        let chunk = page_left.min(max_len - i);
        validate_user_range(pid, addr, chunk, false)?;
        raw_copy(buf.as_mut_ptr(), addr as *const u8, chunk)?;
        let found_nul = match buf[..chunk].iter().position(|&b| b == 0) {
            Some(n) => {
                bytes.extend_from_slice(&buf[..n]);
                true
            }
            None => {
                bytes.extend_from_slice(&buf[..chunk]);
                false
            }
        };
        if found_nul {
            return String::from_utf8(bytes).map_err(|_| SyscallError::EINVAL);
        }
        i += chunk;
    }

    Err(SyscallError::EINVAL)
}

pub(super) fn copy_string_from_user_len(pid: ProcessId, ptr: u64, len: u64, max_len: usize) -> Result<String, SyscallError> {
    let bytes = copy_from_user(pid, ptr, len as usize, max_len)?;
    core::str::from_utf8(&bytes)
        .map(String::from)
        .map_err(|_| SyscallError::EINVAL)
}
