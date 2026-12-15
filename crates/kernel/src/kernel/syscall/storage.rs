//! Storage syscalls (250-253): block-device listing, FAT volume mount/unmount
//! and BSD-flock-style advisory locks on open files.

use alloc::string::String;
use alloc::vec::Vec;

use mikro_abi::{BlkDevInfo, BLK_KIND_DISK, BLK_KIND_PARTITION, LOCK_EX, LOCK_NB, LOCK_SH, LOCK_UN};

use crate::drivers::blockdev::{self, DevKind};
use crate::kernel::scheduler::ProcessId;
use crate::kernel::security::Capability;
use crate::servers::filesystem::{self as vfs, FlockOp, FlockOwner, FlockResult, FILESYSTEM};

use super::abi::{SyscallError, SyscallResult, MAX_PATH_LEN};
use super::copy::{copy_c_string_from_user, copy_to_user};
use super::fd::FD_TABLES;
use super::path::resolve_path;
use super::fs_error_to_syscall;

const MAX_RECORDS: u64 = 64;

fn put_str(dst: &mut [u8], s: &str) {
    let n = s.len().min(dst.len() - 1);
    dst[..n].copy_from_slice(&s.as_bytes()[..n]);
}

/// `blk_list(buf, max)` → number of `BlkDevInfo` records written.
pub(super) fn sys_blk_list(pid: ProcessId, buf: u64, max: u64) -> SyscallResult {
    let devs = blockdev::devices();
    let mounts: Vec<(String, String)> = {
        let fs = FILESYSTEM.lock();
        fs.list_mounts().iter().map(|m| (m.device.clone(), m.mount_point.clone())).collect()
    };
    let n = (devs.len() as u64).min(max).min(MAX_RECORDS) as usize;
    if buf == 0 || n == 0 {
        return Ok(devs.len() as i64); // probe: how many exist
    }
    let rec = core::mem::size_of::<BlkDevInfo>();
    let mut out = alloc::vec![0u8; n * rec];
    for (i, d) in devs.iter().take(n).enumerate() {
        let mut r = BlkDevInfo::zeroed();
        put_str(&mut r.name, d.name());
        put_str(&mut r.model, d.model());
        r.sectors = d.sector_count();
        r.sector_size = d.sector_size();
        r.kind = if d.kind() == DevKind::Disk { BLK_KIND_DISK } else { BLK_KIND_PARTITION };
        if let Some((parent, start, _)) = d.partition_info() {
            put_str(&mut r.parent, &parent);
            r.start_lba = start;
        }
        let path = alloc::format!("/dev/{}", d.name());
        if let Some((_, mp)) = mounts.iter().find(|(dev, _)| *dev == path) {
            put_str(&mut r.mounted_on, mp);
        }
        // SAFETY: BlkDevInfo is repr(C) plain data.
        let bytes = unsafe { core::slice::from_raw_parts(&r as *const BlkDevInfo as *const u8, rec) };
        out[i * rec..(i + 1) * rec].copy_from_slice(bytes);
    }
    copy_to_user(pid, buf, &out)?;
    Ok(n as i64)
}

/// `vol_mount(dev_ptr, path_ptr)` — FAT, read-only. path_ptr 0 = auto.
pub(super) fn sys_vol_mount(pid: ProcessId, dev_ptr: u64, path_ptr: u64) -> SyscallResult {
    crate::kernel::security::check_permission(pid, Capability::FS_MOUNT)?;
    let dev = copy_c_string_from_user(pid, dev_ptr, 64)?;
    let mp = if path_ptr == 0 {
        String::new()
    } else {
        let raw = copy_c_string_from_user(pid, path_ptr, MAX_PATH_LEN)?;
        resolve_path(pid, &raw)
    };
    FILESYSTEM.lock().mount(&dev, &mp, "auto", true).map_err(fs_error_to_syscall)?;
    Ok(0)
}

/// `vol_umount(path_ptr)`.
pub(super) fn sys_vol_umount(pid: ProcessId, path_ptr: u64) -> SyscallResult {
    crate::kernel::security::check_permission(pid, Capability::FS_MOUNT)?;
    let raw = copy_c_string_from_user(pid, path_ptr, MAX_PATH_LEN)?;
    let mp = resolve_path(pid, &raw);
    if !vfs::is_kernel_volume_path(&mp) {
        return Err(SyscallError::EINVAL); // only volumes mounted by vol_mount
    }
    FILESYSTEM.lock().unmount(&mp).map_err(fs_error_to_syscall)?;
    Ok(0)
}

/// Path of `fd` in `pid`'s table if it is an open file.
fn fd_path(pid: ProcessId, fd: i32) -> Option<String> {
    let tables = FD_TABLES.lock();
    let desc = tables.get(&pid)?.get(fd).ok()?;
    desc.as_file().ok().map(|f| f.path.clone())
}

/// `flock_fd(fd, op)` — advisory lock per open file. Blocks (by syscall
/// restart) unless `LOCK_NB`.
pub(super) fn sys_flock_fd(pid: ProcessId, fd: i32, op: u64) -> SyscallResult {
    let path = fd_path(pid, fd).ok_or(SyscallError::EBADF)?;
    let lock_op = match op & !LOCK_NB {
        LOCK_SH => FlockOp::Shared,
        LOCK_EX => FlockOp::Exclusive,
        LOCK_UN => FlockOp::Unlock,
        _ => return Err(SyscallError::EINVAL),
    };
    let canonical = FILESYSTEM.lock().canonical_path(&path);
    let alive = |o: FlockOwner| fd_path(o.pid, o.fd).map_or(false, |p| p == path);
    match vfs::flock(&canonical, FlockOwner { pid, fd }, lock_op, &alive) {
        FlockResult::Granted => Ok(0),
        FlockResult::WouldBlock if op & LOCK_NB != 0 => Err(SyscallError::EAGAIN),
        FlockResult::WouldBlock => Ok(super::SYS_RETRY),
    }
}
