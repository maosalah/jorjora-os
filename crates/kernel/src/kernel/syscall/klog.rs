//! SYS_KLOG_READ — read the structured kernel log ring (`kernel::klog`).
//!
//! Gated by `SYS_AUDIT` (admin role / drivers), like Linux `dmesg_restrict`:
//! kernel log lines can carry kernel addresses that would weaken KASLR-style
//! defences if exposed to every process.

use crate::kernel::scheduler::ProcessId;
use crate::kernel::security::Capability;
use super::abi::{SyscallError, SyscallResult};
use super::copy;

/// Upper bound on one read (the ring holds 256 records of ≤ ~260 text bytes).
const MAX_READ: usize = 96 * 1024;

/// SYS_KLOG_READ(buf, len, since_seq): copy the newest log lines with
/// `seq >= since_seq` that fit in `len` bytes, oldest first, as
/// `[      ms] LEVL subsys   message\n` text. Returns the number of bytes copied.
/// With `buf == 0`, returns the next sequence number (for incremental reads).
pub(super) fn sys_klog_read(pid: ProcessId, buf: u64, len: u64, since: u64) -> SyscallResult {
    crate::kernel::security::check_permission(pid, Capability::SYS_AUDIT)?;
    if buf == 0 {
        return Ok(crate::kernel::klog::bounds().1 as i64);
    }
    if len == 0 {
        return Err(SyscallError::EINVAL);
    }
    let max = (len as usize).min(MAX_READ);
    let (text, _next) = crate::kernel::klog::render_since(since, max);
    if !text.is_empty() {
        copy::copy_to_user(pid, buf, &text)?;
    }
    Ok(text.len() as i64)
}
