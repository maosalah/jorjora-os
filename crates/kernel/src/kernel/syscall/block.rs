//! Block-device syscalls: raw disk sector I/O for the user-space filesystem
//! server (R2). These bypass all filesystem permission checks, so they are gated
//! by the `HW_BLOCK` capability — granted only to `/services/fsd`. This is the
//! thin kernel block transport a Ring-3 `fsd` uses to drive the on-disk MikroFS
//! itself, the first step of pushing the filesystem out of the kernel.
//!
//! Synchronous reads/writes go through the block layer's system disk
//! (`drivers::blockdev::sys_*`), confined to fsd's partition; only the R6
//! async submit/reap demo still talks to the ATA channel directly.

use crate::kernel::scheduler::ProcessId;
use crate::kernel::security::Capability;

use super::abi::{SyscallError, SyscallResult};
use super::copy::{copy_from_user, copy_to_user};

/// 512-byte sectors. Cap a single request so a malicious count can't be used to
/// allocate/copy an unbounded amount of kernel memory.
const SECTOR_SIZE: usize = 512;
const MAX_SECTORS_PER_CALL: u64 = 256; // 128 KiB per request

/// `blk_info()` → number of 512-byte sectors on the primary disk (0 if absent).
pub(super) fn sys_blk_info(pid: ProcessId) -> SyscallResult {
    crate::kernel::security::check_permission(pid, Capability::HW_BLOCK)?;
    // fsd computes its region as `total - 16384`; report the END of its fixed
    // partition (see `ata::fsd_partition`), not the whole disk.
    Ok(crate::drivers::ata::fsd_partition().1 as i64)
}

// R6-P14 — async block I/O. One outstanding async read per system (the ATA channel is
// one-command-at-a-time); `BLK_ASYNC_OWNER` is the submitting pid (+1) so only the
// submitter can reap, and a dead submitter is cleared on teardown via `release_async`.
static BLK_ASYNC_OWNER: core::sync::atomic::AtomicU64 = core::sync::atomic::AtomicU64::new(0);

/// `blk_submit(lba)` — issue a single-sector async read and return immediately. The
/// caller does other work, then `blk_reap`s the data. EBUSY if one is already in flight.
pub(super) fn sys_blk_submit(pid: ProcessId, lba: u64) -> SyscallResult {
    use core::sync::atomic::Ordering;
    crate::kernel::security::check_permission(pid, Capability::HW_BLOCK)?;
    let (lo, hi) = crate::drivers::ata::fsd_partition();
    if lba < lo || lba >= hi {
        return Err(SyscallError::EINVAL); // confined to fsd's partition (see blk_read)
    }
    let me = pid + 1;
    let owner = BLK_ASYNC_OWNER.load(Ordering::Acquire);
    if owner != 0 && owner != me {
        return Err(SyscallError::EBUSY); // another process has a read outstanding
    }
    crate::drivers::ata::async_submit(lba).map_err(|_| SyscallError::EBUSY)?;
    BLK_ASYNC_OWNER.store(me, Ordering::Release);
    Ok(0)
}

/// `blk_reap(buf)` → 0 = still pending; 1 = done (polled); 2 = done (completion IRQ).
/// Fills `buf` (512 bytes) with the sector when done.
pub(super) fn sys_blk_reap(pid: ProcessId, buf: u64) -> SyscallResult {
    use core::sync::atomic::Ordering;
    crate::kernel::security::check_permission(pid, Capability::HW_BLOCK)?;
    let me = pid + 1;
    if BLK_ASYNC_OWNER.load(Ordering::Acquire) != me {
        return Err(SyscallError::EINVAL); // nothing of yours outstanding
    }
    super::copy::validate_user_range(pid, buf, SECTOR_SIZE, true)?;
    let mut sector = [0u8; SECTOR_SIZE];
    match crate::drivers::ata::async_reap(&mut sector) {
        Ok(None) => Ok(0), // pending — CPU free to do other work
        Ok(Some(via_irq)) => {
            BLK_ASYNC_OWNER.store(0, Ordering::Release);
            copy_to_user(pid, buf, &sector)?;
            Ok(if via_irq { 2 } else { 1 })
        }
        Err(_) => {
            BLK_ASYNC_OWNER.store(0, Ordering::Release);
            crate::drivers::ata::async_abort();
            Err(SyscallError::EIO)
        }
    }
}

/// Release any outstanding async read owned by a dying process (called on teardown).
pub fn release_async(pid: ProcessId) {
    use core::sync::atomic::Ordering;
    let me = pid + 1;
    if BLK_ASYNC_OWNER.compare_exchange(me, 0, Ordering::AcqRel, Ordering::Relaxed).is_ok() {
        crate::drivers::ata::async_abort();
    }
}

/// `blk_read(lba, count, buf)` — read `count` sectors starting at `lba` into the
/// user buffer `buf` (count*512 bytes). Returns sectors read.
pub(super) fn sys_blk_read(pid: ProcessId, lba: u64, count: u64, buf: u64) -> SyscallResult {
    crate::kernel::security::check_permission(pid, Capability::HW_BLOCK)?;
    if count == 0 || count > MAX_SECTORS_PER_CALL {
        return Err(SyscallError::EINVAL);
    }
    // Raw block access is confined to fsd's partition: MikroFS, its journal
    // and the boot area are not the block server's to read or overwrite.
    let (lo, hi) = crate::drivers::ata::fsd_partition();
    if lba < lo || lba.checked_add(count).map_or(true, |e| e > hi) {
        return Err(SyscallError::EINVAL);
    }
    let total = (count as usize) * SECTOR_SIZE;
    // Bounds-check the destination before doing any disk I/O.
    super::copy::validate_user_range(pid, buf, total, true)?;

    // Through the block layer's system disk (the ATA adapter reads with the
    // interrupt-driven R6 path and recovers timeouts with SRST + retry).
    let mut out: alloc::vec::Vec<u8> = alloc::vec![0u8; total];
    crate::drivers::blockdev::sys_read_sectors(lba, count as usize, &mut out).map_err(|_| SyscallError::EIO)?;
    copy_to_user(pid, buf, &out)?;
    Ok(count as i64)
}

/// `blk_write(lba, count, buf)` — write `count` sectors starting at `lba` from the
/// user buffer `buf`. Returns sectors written.
pub(super) fn sys_blk_write(pid: ProcessId, lba: u64, count: u64, buf: u64) -> SyscallResult {
    crate::kernel::security::check_permission(pid, Capability::HW_BLOCK)?;
    if count == 0 || count > MAX_SECTORS_PER_CALL {
        return Err(SyscallError::EINVAL);
    }
    // Raw block access is confined to fsd's partition: MikroFS, its journal
    // and the boot area are not the block server's to read or overwrite.
    let (lo, hi) = crate::drivers::ata::fsd_partition();
    if lba < lo || lba.checked_add(count).map_or(true, |e| e > hi) {
        return Err(SyscallError::EINVAL);
    }
    let total = (count as usize) * SECTOR_SIZE;
    let data = copy_from_user(pid, buf, total, total)?;
    if data.len() != total {
        return Err(SyscallError::EINVAL);
    }
    // Through the block layer's system disk; an error (after the driver's own
    // SRST + retry) is reported to fsd, which rolls its transaction back.
    crate::drivers::blockdev::sys_write_sectors(lba, count as usize, &data).map_err(|_| SyscallError::EIO)?;
    Ok(count as i64)
}
