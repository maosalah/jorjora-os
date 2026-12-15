//! Filesystem syscalls + VFS-persistence policy.
//!
//! The classic file API (`open`/`close`/`read`/`write`/`seek`/`stat`/`readdir`/
//! `mkdir`/`unlink`/`rename`/`link`/`symlink`/`chmod`/`chown`/…) over the kernel
//! VFS. `read`/`write`/`close` transparently handle the three fd kinds: real
//! files, sockets (delegated to `net`), and GUI-terminal child stdio (delegated to
//! `terminal`). Mutations to *persistent* paths are mirrored to the on-disk
//! MikroFS by the `*_to_disk` helpers (synthetic trees like `/dev`, `/proc`, `/bin`
//! are rebuilt each boot and never persisted). Path resolution, sandboxing, and
//! quota uid live in shared helpers (`super::{resolve_path, sandbox_check,
//! process_uid, …}`).

use alloc::format;
use alloc::vec::Vec;

use lazy_static::lazy_static;
use spin::RwLock;

use crate::kernel::scheduler::ProcessId;
use crate::kernel::security::Capability;
use crate::servers::filesystem::{FileType, FILESYSTEM};

use super::abi::{
    SyscallError, SyscallResult, MAX_IO_SIZE, MAX_PATH_LEN, O_ACCMODE, O_APPEND, O_CREAT, O_RDONLY,
    O_RDWR, O_TRUNC, O_WRONLY,
};
use super::copy::*;
use super::fd::*;
use super::net::{socket_recv, socket_send, socket_type_of, with_blocking_net};
use super::path::{cwd_for_pid, resolve_path, split_parent_name, PROCESS_CWDS};
use super::persist::*;
use super::pipe::{fd_redirected, pipe_read, pipe_write, reader_at, writer_at};
use super::terminal::{term_capture_write, term_read_stdin};
use super::{fill_fixed, fs_error_to_syscall, process_uid, sandbox_check};

// Wire layouts now live in the shared ABI crate (single source of truth).
use mikro_abi::{DirEntry as SysDirEntry, Stat as SysStat};

/// Largest file a process may create via `write`/`seek`. The VFS keeps file
/// contents in the (96 MiB) kernel heap and `write` snapshots the whole file, so
/// this must stay a small fraction of the heap.
const MAX_FILE_SIZE: usize = 16 * 1024 * 1024;


fn file_type_code(file_type: FileType) -> u32 {
    match file_type {
        FileType::Regular => 1,
        FileType::Directory => 2,
        FileType::Symlink => 3,
        FileType::BlockDevice => 4,
        FileType::CharDevice => 5,
        FileType::MountPoint => 6,
    }
}

fn stat_from_info(info: crate::servers::filesystem::FileInfo) -> SysStat {
    let mut flags = 0u32;
    if info.hidden {
        flags |= 1 << 0;
    }
    if info.locked {
        flags |= 1 << 1;
    }
    SysStat {
        file_type: file_type_code(info.file_type),
        mode: (info.mode & 0o777) as u32,
        uid: info.owner_uid,
        gid: info.owner_gid,
        size: info.size,
        flags,
        mtime: 0,
        atime: 0,
        ctime: 0,
    }
}

fn dir_entry_from_info(info: crate::servers::filesystem::FileInfo) -> SysDirEntry {
    let stat = stat_from_info(info.clone());
    let mut entry = SysDirEntry {
        name: [0; 128],
        file_type: stat.file_type,
        mode: stat.mode,
        uid: stat.uid,
        gid: stat.gid,
        size: stat.size,
        flags: stat.flags,
        reserved: 0,
    };
    fill_fixed(&mut entry.name, info.name.as_bytes());
    entry
}

fn copy_stat_to_user(pid: ProcessId, path: &str, out_ptr: u64) -> SyscallResult {
    let info = {
        let fs = FILESYSTEM.lock();
        fs.stat(path).map_err(fs_error_to_syscall)?
    };
    let mut stat = stat_from_info(info);
    // Persistent files carry real timestamps in MikroFS; surface them.
    if let Some(disk_name) = disk_name_for_path(path) {
        if let Some(mt) = crate::servers::mikrofs::mtime(&disk_name) {
            stat.mtime = mt;
        }
        if let Some(at) = crate::servers::mikrofs::atime(&disk_name) {
            stat.atime = at;
        }
        if let Some(ct) = crate::servers::mikrofs::ctime(&disk_name) {
            stat.ctime = ct;
        }
    }
    copy_object_to_user(pid, out_ptr, &stat)?;
    Ok(0)
}


fn record_open_file(pid: ProcessId, fd: i32, path: &str) {
    let mut pm = crate::kernel::process::PROCESS_MANAGER.lock();
    if let Some(process) = pm.get_process_mut(pid) {
        process.open_files.push(format!("{}:{}", fd, path));
    }
}

fn record_closed_file(pid: ProcessId, fd: i32) {
    let prefix = format!("{}:", fd);
    let mut pm = crate::kernel::process::PROCESS_MANAGER.lock();
    if let Some(process) = pm.get_process_mut(pid) {
        process.open_files.retain(|entry| !entry.starts_with(&prefix));
    }
}


pub(super) fn sys_open(pid: ProcessId, path_ptr: u64, flags: i32) -> SyscallResult {
    let raw_path = copy_c_string_from_user(pid, path_ptr, MAX_PATH_LEN)?;
    let resolved = resolve_path(pid, &raw_path);
    // /fsd is served by the Ring-3 filesystem server, not the in-kernel VFS.
    if fsd_serves(&resolved) {
        return fsd_finish(pid, fsd_open(pid, &resolved, flags));
    }
    // Follow symlinks to the real target (no-op for non-symlink paths). The
    // sandbox check below then runs on the *resolved* path (no symlink escapes).
    let path = { FILESYSTEM.lock().realpath(&resolved) };

    let access = flags & O_ACCMODE;
    let (readable, writable) = match access {
        O_RDONLY => (true, false),
        O_WRONLY => (false, true),
        O_RDWR => (true, true),
        _ => return Err(SyscallError::EINVAL),
    };

    sandbox_check(pid, &path, writable)?;

    if readable {
        crate::kernel::security::check_permission(pid, Capability::FS_READ)?;
    }
    if writable {
        crate::kernel::security::check_permission(pid, Capability::FS_WRITE)?;
    }
    if flags & O_CREAT != 0 {
        crate::kernel::security::check_permission(pid, Capability::FS_CREATE)?;
    }

    let uid = process_uid(pid);
    let mut created = false;
    {
        let mut fs = FILESYSTEM.lock();
        if !fs.exists(&path) {
            if flags & O_CREAT == 0 {
                return Err(SyscallError::ENOENT);
            }
            // Enforce the inode quota before allocating a new file.
            crate::servers::quota::check_inode(uid).map_err(|_| SyscallError::EDQUOT)?;
            let (parent, name) = split_parent_name(&path)?;
            fs.create_file(&parent, &name).map_err(fs_error_to_syscall)?;
            created = true;
        }

        let info = fs
            .open_file(&path, readable, writable)
            .map_err(fs_error_to_syscall)?;
        if info.file_type != FileType::Regular {
            return Err(SyscallError::EISDIR);
        }
    }

    // C-9: disk first, then the VFS. A truncation that fails on disk leaves
    // the VFS untouched (COW keeps the old on-disk content), so RAM and disk
    // never disagree; the freed bytes are credited only once it succeeded.
    let truncate = writable && flags & O_TRUNC != 0;
    let old_len = if truncate {
        FILESYSTEM.lock().stat(&path).map(|i| i.size).unwrap_or(0)
    } else {
        0
    };
    if created || truncate {
        let disk_path = FILESYSTEM.lock().canonical_path(&path);
        if let Err(e) = sync_content_to_disk(&disk_path, &[]) {
            if created {
                // Undo the RAM-only create so a retry starts clean.
                let _ = FILESYSTEM.lock().delete(&path);
            }
            return Err(e);
        }
    }
    if truncate {
        FILESYSTEM.lock().write_file(&path, &[]).map_err(fs_error_to_syscall)?;
        if is_persistent_path(&path) && old_len > 0 {
            crate::servers::quota::remove_usage(uid, old_len);
        }
    }
    if created {
        crate::servers::quota::add_usage(uid, 0, 1); // one inode
    }

    let offset = if writable && flags & O_APPEND != 0 {
        let fs = FILESYSTEM.lock();
        fs.stat(&path).map_err(fs_error_to_syscall)?.size as usize
    } else {
        0
    };

    let desc = FileDescriptor::file(FileState {
        path: path.clone(),
        offset,
        readable,
        writable,
        append: writable && flags & O_APPEND != 0,
    });

    let fd = {
        let mut tables = FD_TABLES.lock();
        let table = tables.entry(pid).or_insert_with(ProcessFdTable::new);
        table.alloc(desc)?
    };
    record_open_file(pid, fd, &path);
    Ok(fd as i64)
}

pub(super) fn sys_close(pid: ProcessId, fd: i32) -> SyscallResult {
    let closed = {
        let mut tables = FD_TABLES.lock();
        let table = tables.get_mut(&pid).ok_or(SyscallError::EBADF)?;
        table.close(fd)?
    };
    // A socket fd owns a kernel socket; tear it down (TCP sends a FIN if open).
    if let Some(id) = closed.socket_id() {
        if matches!(socket_type_of(id), Ok(crate::drivers::network::SocketType::Tcp)) {
            with_blocking_net(pid, || crate::drivers::network::tcp_close(id));
        }
        crate::drivers::network::close_socket(id);
    }
    drop(closed);
    record_closed_file(pid, fd);
    Ok(0)
}

/// Durability barrier. MikroOS file writes are write-through: `sys_write`
/// already persists content via the journal + an ATA cache flush, so by the
/// time data reaches disk it is durable. `fsync` therefore just validates the
/// descriptor and returns success (POSIX compatibility for callers that fsync).
pub(super) fn sys_fsync(pid: ProcessId, fd: i32) -> SyscallResult {
    let tables = FD_TABLES.lock();
    let table = tables.get(&pid).ok_or(SyscallError::EBADF)?;
    table.get(fd)?; // EBADF if not open
    Ok(0)
}

pub(super) fn sys_read(pid: ProcessId, fd: i32, buf_ptr: u64, count: u64) -> SyscallResult {
    // Pipe read ends (including a stdin redirected to a pipe): the end is an
    // already-granted object, so no FS capability applies.
    if let Some(end) = reader_at(pid, fd) {
        return pipe_read(pid, &end, buf_ptr, count);
    }

    crate::kernel::security::check_permission(pid, Capability::FS_READ)?;

    // fd 0 falls back to the terminal / console stdin only while it has not been
    // redirected (`< file` or dup2); a redirected fd 0 takes the normal fd path.
    if fd == 0 && !fd_redirected(pid, 0) {
        // stdin: deliver bytes from the foreground keyboard queue (printable
        // characters as UTF-8, navigation keys as ANSI escape sequences).
        let max_count = core::cmp::min(count as usize, MAX_IO_SIZE);
        if max_count == 0 {
            return Ok(0);
        }
        validate_user_range(pid, buf_ptr, max_count, true)?;

        // A GUI-terminal child reads stdin forwarded by the terminal, not the
        // global console queue (which the compositor itself drains).
        if let Some(bytes) = term_read_stdin(pid, max_count) {
            if bytes.is_empty() {
                return Err(SyscallError::EAGAIN);
            }
            copy_to_user(pid, buf_ptr, &bytes)?;
            return Ok(bytes.len() as i64);
        }

        let bytes = crate::drivers::keyboard::stdin_drain(max_count);
        if bytes.is_empty() {
            // Nothing buffered yet. Return EAGAIN *without* descheduling: the
            // process stays the current/running task so the syscall return
            // value (EAGAIN) actually reaches its rax. The userspace runtime
            // retries after issuing SYS_YIELD, which performs the cooperative
            // reschedule via saved-context switch. Descheduling here instead
            // would leave the process Waiting with a never-delivered return
            // value (and a garbage rax on resume) — i.e. a hang.
            return Err(SyscallError::EAGAIN);
        }
        copy_to_user(pid, buf_ptr, &bytes)?;
        return Ok(bytes.len() as i64);
    }

    let max_count = core::cmp::min(count as usize, MAX_IO_SIZE);
    validate_user_range(pid, buf_ptr, max_count, true)?;

    // Socket fds: read() == recv().
    let sock_id = {
        let tables = FD_TABLES.lock();
        let table = tables.get(&pid).ok_or(SyscallError::EBADF)?;
        table.get(fd)?.socket_id()
    };
    if let Some(id) = sock_id {
        return socket_recv(pid, id, buf_ptr, max_count);
    }

    let (path, offset) = {
        let tables = FD_TABLES.lock();
        let table = tables.get(&pid).ok_or(SyscallError::EBADF)?;
        let desc = table.get(fd)?.as_file()?;
        if !desc.readable {
            return Err(SyscallError::EBADF);
        }
        (desc.path.clone(), desc.offset)
    };

    if fsd_serves(&path) {
        return fsd_read(pid, &path, offset, max_count, buf_ptr, fd);
    }

    // Copy ONLY the requested window out of the file, not the whole file. The
    // previous `.to_vec()` cloned the entire file on every read(), so reading a
    // large file in fixed-size chunks was O(file_size²) — a 2.36 MB asset read in
    // 8 KiB chunks copied ~680 MB. Now each read copies at most `max_count` bytes.
    let window = {
        let fs = FILESYSTEM.lock();
        let data = fs.read_file(&path).map_err(fs_error_to_syscall)?;
        if offset >= data.len() || max_count == 0 {
            alloc::vec::Vec::new()
        } else {
            let end = core::cmp::min(offset + max_count, data.len());
            data[offset..end].to_vec()
        }
    };
    if window.is_empty() {
        return Ok(0);
    }

    let end = offset + window.len();
    copy_to_user(pid, buf_ptr, &window)?;

    {
        let mut tables = FD_TABLES.lock();
        if let Some(table) = tables.get_mut(&pid) {
            if let Ok(desc) = table.get_mut(fd) {
                if let Ok(state) = desc.as_file_mut() {
                    state.offset = end;
                }
            }
        }
    }

    // relatime: advance access time (persists at most once per read-after-modify).
    if let Some(disk_name) = disk_name_for_path(&path) {
        let now = crate::drivers::rtc::unix_secs() as u32;
        crate::servers::mikrofs::touch_atime(&disk_name, now);
    }

    crate::kernel::process::PROCESS_MANAGER.lock().add_disk_bytes(pid, window.len() as u64);
    Ok(window.len() as i64)
}

pub(super) fn sys_write(pid: ProcessId, fd: i32, buf_ptr: u64, count: u64) -> SyscallResult {
    // Pipe write ends (including a stdout/stderr redirected to a pipe).
    if let Some(end) = writer_at(pid, fd) {
        return pipe_write(pid, &end, buf_ptr, count);
    }

    // Is fd 1/2 redirected (to a file)? Then it takes the normal fd path below.
    let std_redirected = (fd == 1 || fd == 2) && fd_redirected(pid, fd);

    // Socket fds: write() == send() (NET caps enforced in socket_send, not FS_WRITE).
    if fd >= 3 || std_redirected {
        let sock_id = {
            let tables = FD_TABLES.lock();
            tables.get(&pid).and_then(|t| t.get(fd).ok().and_then(|d| d.socket_id()))
        };
        if let Some(id) = sock_id {
            let data = copy_from_user(pid, buf_ptr, count as usize, MAX_IO_SIZE)?;
            return socket_send(pid, id, &data);
        }
    }

    crate::kernel::security::check_permission(pid, Capability::FS_WRITE)?;
    let data = copy_from_user(pid, buf_ptr, count as usize, MAX_IO_SIZE)?;

    if (fd == 1 || fd == 2) && !std_redirected {
        // Write to serial (no VGA lock held during interrupt).
        use crate::drivers::serial::SERIAL1;
        {
            let mut s = SERIAL1.lock();
            for byte in &data {
                s.send(*byte);
            }
        }
        // If this process was launched by a GUI terminal, its console output is
        // captured into a buffer the terminal drains — don't also paint it onto
        // the VGA text grid (invisible under the compositor, and it would corrupt
        // the shared text console state).
        if term_capture_write(pid, &data) {
            return Ok(data.len() as i64);
        }
        // Also write to VGA using the writers's force-print path so the user
        // can see the output in the QEMU window.  We use serial_print which
        // goes through a separate, non-VGA path, then print the text directly
        // to the VGA writer by acquiring it separately.
        // Use a raw write to avoid any recursive lock: the VGA WRITER mutex is
        // a spin lock; if it is free we print, otherwise we skip (non-blocking).
        if let Some(mut w) = crate::drivers::vga::WRITER.try_lock() {
            if let Ok(s) = core::str::from_utf8(&data) {
                for c in s.chars() {
                    w.write_char(c);
                }
            }
        }
        return Ok(data.len() as i64);
    }

    let (path, start_offset, append) = {
        let tables = FD_TABLES.lock();
        let table = tables.get(&pid).ok_or(SyscallError::EBADF)?;
        let desc = table.get(fd)?.as_file()?;
        if !desc.writable {
            return Err(SyscallError::EBADF);
        }
        (desc.path.clone(), desc.offset, desc.append)
    };

    if fsd_serves(&path) {
        return fsd_write(pid, &path, start_offset, &data, fd);
    }

    let uid = process_uid(pid);
    let persistent = is_persistent_path(&path);
    let (new_offset, content, old_len, new_len) = {
        let fs = FILESYSTEM.lock();
        let mut content = fs.snapshot_for_write(&path).map_err(fs_error_to_syscall)?;
        let old_len = content.len();
        let offset = if append { content.len() } else { start_offset };
        // Bound the resulting file size BEFORE any `resize`: a seek far past EOF
        // followed by a 1-byte write would otherwise make the kernel allocate the
        // whole gap while holding FILESYSTEM (heap exhaustion / capacity-overflow
        // panic with the lock held = every later FS syscall deadlocks).
        if offset.checked_add(data.len()).map_or(true, |end| end > MAX_FILE_SIZE) {
            return Err(SyscallError::EFBIG);
        }
        if offset > content.len() {
            content.resize(offset, 0);
        }
        let end = offset.saturating_add(data.len());
        if end > content.len() {
            content.resize(end, 0);
        }
        content[offset..end].copy_from_slice(&data);
        let new_len = content.len();
        // Enforce the block quota for any growth before committing — but only for
        // persistent (real-disk) paths. Synthetic tmpfs paths (/tmp, /dev, /proc,
        // /sys) are ephemeral RAM and must not count against the disk quota.
        if new_len > old_len && persistent {
            crate::servers::quota::check_alloc(uid, (new_len - old_len) as u64)
                .map_err(|_| SyscallError::EDQUOT)?;
        }
        (end, content, old_len, new_len)
    };

    // C-9: write the disk BEFORE the VFS. MikroFS writes are copy-on-write, so
    // an EIO here leaves the old on-disk file intact and we return before
    // touching the RAM copy or the quota: RAM, disk and quota stay consistent.
    // Hardlinks share storage: persist to the canonical name so every linked
    // name reads the update (and the link entries stay pointers on disk).
    let disk_path = FILESYSTEM.lock().canonical_path(&path);
    sync_content_to_disk(&disk_path, &content)?;

    // Now the VFS. It can only fail if the file changed under us since the
    // snapshot (deleted / made read-only by another process); then roll the
    // disk back to whatever the VFS holds so the two agree again.
    let vfs_result = FILESYSTEM.lock().write_file(&path, &content);
    if let Err(e) = vfs_result {
        if persistent {
            let current = { FILESYSTEM.lock().read_file(&disk_path).map(|b| b.to_vec()) };
            match current {
                Ok(old) => {
                    let _ = sync_content_to_disk(&disk_path, &old);
                }
                Err(_) => {
                    let _ = remove_from_disk(&disk_path);
                }
            }
        }
        return Err(fs_error_to_syscall(e));
    }

    // Charge (or credit) the block-usage delta to the writer's quota (persistent
    // paths only — RAM-only /tmp and synthetic trees don't consume disk blocks).
    if persistent {
        if new_len >= old_len {
            crate::servers::quota::add_usage(uid, (new_len - old_len) as u64, 0);
        } else {
            crate::servers::quota::remove_usage(uid, (old_len - new_len) as u64);
        }
    }

    {
        let mut tables = FD_TABLES.lock();
        if let Some(table) = tables.get_mut(&pid) {
            if let Ok(desc) = table.get_mut(fd) {
                if let Ok(state) = desc.as_file_mut() {
                    state.offset = new_offset;
                }
            }
        }
    }

    crate::kernel::process::PROCESS_MANAGER.lock().add_disk_bytes(pid, data.len() as u64);
    Ok(data.len() as i64)
}

pub(super) fn sys_seek(pid: ProcessId, fd: i32, offset: i64, whence: i32) -> SyscallResult {
    let (path, current) = {
        let tables = FD_TABLES.lock();
        let table = tables.get(&pid).ok_or(SyscallError::EBADF)?;
        let desc = table.get(fd)?.as_file()?;
        (desc.path.clone(), desc.offset as i64)
    };

    let size = {
        let fs = FILESYSTEM.lock();
        fs.stat(&path).map_err(fs_error_to_syscall)?.size as i64
    };

    let new_offset = match whence {
        0 => offset,
        1 => current.saturating_add(offset),
        2 => size.saturating_add(offset),
        _ => return Err(SyscallError::EINVAL),
    };
    if new_offset < 0 {
        return Err(SyscallError::EINVAL);
    }
    if new_offset as u64 > MAX_FILE_SIZE as u64 {
        return Err(SyscallError::EFBIG);
    }

    {
        let mut tables = FD_TABLES.lock();
        let table = tables.get_mut(&pid).ok_or(SyscallError::EBADF)?;
        let desc = table.get_mut(fd)?;
        desc.as_file_mut()?.offset = new_offset as usize;
    }

    Ok(new_offset)
}

pub(super) fn sys_stat(pid: ProcessId, path_ptr: u64, out_ptr: u64) -> SyscallResult {
    // Metadata disclosure (size/mode/uid/gid/mtime) is a read: gate it on FS_READ,
    // matching sys_open/sys_readdir. Without this a process explicitly denied
    // FS_READ could still probe file existence and metadata across its sandbox.
    crate::kernel::security::check_permission(pid, Capability::FS_READ)?;
    let raw_path = copy_c_string_from_user(pid, path_ptr, MAX_PATH_LEN)?;
    let resolved = resolve_path(pid, &raw_path);

    // fsd-served subtrees (the mount table) are handled by the Ring-3 filesystem
    // server, not the in-kernel VFS. Boot-critical paths (/System, /Users, /etc, ...)
    // stay on the in-kernel VFS below.
    if fsd_serves(&resolved) {
        sandbox_check(pid, &resolved, false)?;
        return fsd_stat(pid, &resolved, out_ptr);
    }

    // stat follows symlinks (use readlink for the link itself).
    let path = { FILESYSTEM.lock().realpath(&resolved) };
    sandbox_check(pid, &path, false)?;
    copy_stat_to_user(pid, &path, out_ptr)
}

// ── /fsd routing: filesystem syscalls served by the Ring-3 `fsd` process ──────
//
// Paths under `/fsd` are owned by the user-space filesystem server, not the
// in-kernel VFS. Each syscall body below forwards its request over the FS-server
// RPC transport and, while the reply is outstanding, returns `SYS_RETRY` (the
// syscall re-runs each tick) so the caller cooperatively blocks. `fs_rpc` is
// idempotent per caller, so the re-runs don't resubmit. This keeps the boot-
// critical paths (/, /system, /bin, /etc, ...) on the in-kernel VFS while proving
// the full create/read/write/list/stat/unlink path through user space.

// Mount points routed to the Ring-3 filesystem server instead of the in-kernel
// VFS. The routing is generic (a mount table, not a hardcoded prefix): each entry
// is a subtree fsd owns end-to-end. `/fsd` is the original proof mount; `/data` is
// a second real path, demonstrating that *any* non-boot-critical subtree can be
// served from user space. Boot-critical paths (`/`, `/system`, `/bin`, `/etc`) are
// deliberately absent — they are read during early boot (exec, login, services)
// before fsd exists, so migrating them requires an in-kernel embedded boot-fs
// (initrd-style) that stays resident; see architecture.md §R2.
lazy_static! {
    /// Live fsd mount table — **runtime-mutable** to support the initrd→fsd *pivot*:
    /// a subtree starts in the resident boot-fs and is moved onto fsd at runtime once
    /// fsd is up. `/Volumes` is deliberately absent at boot; it is pivoted in by
    /// `sys_fs_ready`, demonstrating the handoff on a non-boot-critical tree. (`/Users`
    /// and `/Applications` stay resident until a full boot pivot exists — see §15 R2.)
    static ref FSD_MOUNTS: RwLock<Vec<&'static str>> =
        RwLock::new(alloc::vec!["/fsd", "/Library", "/Developer", "/Recovery"]);
}

/// True for paths owned by the Ring-3 filesystem server (any live mount subtree).
pub(super) fn fsd_serves(path: &str) -> bool {
    // Kernel-mounted volumes (FAT under /Volumes/<name>) stay on the VFS even
    // inside an fsd-routed tree.
    if crate::servers::filesystem::is_kernel_volume_path(path) {
        return false;
    }
    FSD_MOUNTS.read().iter().any(|m| {
        path == *m || (path.len() > m.len() && path.starts_with(m) && path.as_bytes()[m.len()] == b'/')
    })
}

/// True if `path` is a mount root itself (e.g. `/fsd`, `/Library`) — a directory.
fn fsd_is_root(path: &str) -> bool {
    FSD_MOUNTS.read().iter().any(|m| path == *m)
}

/// Add a subtree to the live fsd mount table (idempotent).
fn add_mount(tree: &'static str) {
    let mut m = FSD_MOUNTS.write();
    if !m.contains(&tree) {
        m.push(tree);
    }
}

/// Recursively seed a resident subtree's contents into fsd: directories (including
/// empty ones) via `seed_mkdir`, files via `seed_write`. Returns the entry count.
fn pivot_seed_dir(dir: &str) -> usize {
    let entries = { FILESYSTEM.lock().read_dir(dir).unwrap_or_default() };
    let mut count = 0usize;
    for info in entries {
        let path = format!("{}/{}", dir, info.name);
        match info.file_type {
            FileType::Directory | FileType::MountPoint => {
                super::fsd::seed_mkdir_owned(&path, info.owner_uid, info.owner_gid, info.mode as u32);
                count += 1;
                count += pivot_seed_dir(&path); // recurse into the subtree
            }
            FileType::Regular => {
                let content = { FILESYSTEM.lock().read_file(&path).map(|b| b.to_vec()).unwrap_or_default() };
                super::fsd::seed_write_owned(&path, &content, info.owner_uid, info.owner_gid, info.mode as u32);
                count += 1;
            }
            _ => {}
        }
    }
    count
}

/// Subtrees handed off to fsd by the boot-fs pivot. `/Applications` (app binaries,
/// launched via exec-from-fsd) joins the mutable Data-volume trees and `/Users`.
/// Subtrees routed to the Ring-3 fsd. `/Applications` stays on the resident
/// boot filesystem: the apps ship in the boot image (spawn runs them from
/// there), and copying ~10 MiB of binaries into fsd's small data volume used
/// up its space and inodes and delayed every first boot after a rebuild.
const PIVOT_TREES: [&str; 2] = ["/Volumes", "/Users"];

/// mikrofs marker: copies of /Applications left in fsd by older kernels have
/// been removed (once), returning their space to user data.
const APPS_UNSEEDED_DISK: &str = "etc/apps_unseeded";

/// mikrofs name (no leading slash) of the persisted exec-manifest digest — the
/// build stamp of the `/Applications` binaries last seeded into fsd.
const EXEC_STAMP_DISK: &str = "etc/exec_manifest_stamp";

/// Re-seed a resident subtree into fsd, *replacing* files that already exist there:
/// each regular file is unlinked before being rewritten because fsd's write op never
/// shrinks an inode (a smaller rebuilt binary would keep stale tail bytes and fail
/// exec signature verification). Directories are mkdir'd idempotently.
#[allow(dead_code)] // kept for re-seeding pivoted trees (unused since /Applications left fsd)
fn refresh_seed_dir(dir: &str) -> usize {
    let entries = { FILESYSTEM.lock().read_dir(dir).unwrap_or_default() };
    let mut count = 0usize;
    for info in entries {
        let path = format!("{}/{}", dir, info.name);
        match info.file_type {
            FileType::Directory | FileType::MountPoint => {
                super::fsd::seed_mkdir_owned(&path, info.owner_uid, info.owner_gid, info.mode as u32);
                count += 1;
                count += refresh_seed_dir(&path);
            }
            FileType::Regular => {
                let content = { FILESYSTEM.lock().read_file(&path).map(|b| b.to_vec()).unwrap_or_default() };
                super::fsd::seed_unlink(&path);
                super::fsd::seed_write_owned(&path, &content, info.owner_uid, info.owner_gid, info.mode as u32);
                count += 1;
            }
            _ => {}
        }
    }
    count
}

/// Remount of a volume written before FSD2 inodes carried ownership: stamp
/// the owner/mode of every resident (VFS) node of `dir` onto the matching fsd
/// inode, but only where fsd has no ownership record yet. Legacy children of
/// those nodes inherit the nearest stamped ancestor's owner inside fsd, so
/// e.g. everything under `/Users/user` stays its user's after the upgrade.
fn migrate_legacy_owners(dir: &str) -> usize {
    let entries = { FILESYSTEM.lock().read_dir(dir).unwrap_or_default() };
    let mut count = 0usize;
    for info in entries {
        let path = format!("{}/{}", dir, info.name);
        if matches!(info.file_type, FileType::Directory | FileType::MountPoint | FileType::Regular) {
            let flags = super::fsd::SETOWNER_OWNER | super::fsd::SETOWNER_MODE | super::fsd::SETOWNER_LEGACY_ONLY;
            super::fsd::seed_setowner(&path, info.owner_uid, info.owner_gid, info.mode, flags);
            count += 1;
        }
        if matches!(info.file_type, FileType::Directory | FileType::MountPoint) {
            count += migrate_legacy_owners(&path);
        }
    }
    count
}

/// Route a resident subtree to fsd (add it to the live mount table). On a *fresh*
/// fsd format the caller also seeds the tree's resident contents first; on a remount
/// the data is already on fsd's disk, so only the mount is (re)enabled.
fn pivot_to_fsd(tree: &'static str, seed: bool) {
    if seed {
        let count = pivot_seed_dir(tree);
        crate::serial_println!("[pivot] {} -> Ring-3 fsd ({} entries seeded from boot-fs)", tree, count);
    } else {
        let n = if tree == "/Applications" { 0 } else { migrate_legacy_owners(tree) };
        crate::serial_println!(
            "[pivot] {} -> Ring-3 fsd (remount; data already on disk; {} legacy owner stamp(s) queued)",
            tree, n
        );
    }
    add_mount(tree);
}

lazy_static! {
    /// Per-caller accumulator for reading a whole fsd-served executable across
    /// `SYS_RETRY` re-runs (the transport replies in <=512-byte chunks, and exec
    /// happens in a re-runnable user-syscall context). pid → (path, bytes-so-far).
    static ref EXEC_READS: RwLock<alloc::collections::BTreeMap<ProcessId, (alloc::string::String, Vec<u8>)>> =
        RwLock::new(alloc::collections::BTreeMap::new());
}

/// Read an entire fsd-served file into memory, one transport chunk per call,
/// accumulating across `SYS_RETRY`. Returns `Ok(Some(bytes))` when the whole file
/// has been read, `Ok(None)` if the caller should return `SYS_RETRY`, `Err` on I/O
/// failure. This is what lets the kernel ELF-load a binary that lives only on fsd
/// (exec-from-fsd — the last piece for moving /Applications off the resident boot-fs).
pub(super) fn fsd_read_file_full(pid: ProcessId, path: &str) -> Result<Option<Vec<u8>>, SyscallError> {
    // Fast path: an /Applications binary that ships in the boot image runs from
    // the resident copy. `heal_app_copy` would replace any differing fsd bytes
    // with exactly these anyway, so streaming the fsd copy first only added a
    // wait — and right after boot (fresh disk, or a rebuilt kernel re-seeding
    // /Applications) fsd's queue is full of seed writes, which held the first
    // desktop launch for 30-50 s. Apps that exist only on fsd still stream.
    if path.starts_with("/Applications/") {
        let resident = { FILESYSTEM.lock().read_file(path).ok().map(|b| b.to_vec()) };
        if let Some(bytes) = resident {
            EXEC_READS.write().remove(&pid);
            return Ok(Some(bytes));
        }
    }
    let off = EXEC_READS.read().get(&pid).map(|(_, b)| b.len()).unwrap_or(0);
    let chunk = super::fsd::MAX_REPLY; // one transport chunk per round-trip
    match super::fsd::fs_rpc(pid, super::fsd::FS_OP_READ, path, off as u64, chunk as u64, &[]) {
        super::fsd::FsRpc::Pending => Ok(None),
        super::fsd::FsRpc::Done { status, data } => {
            if status < 0 {
                EXEC_READS.write().remove(&pid);
                // A missing/unreadable /Applications copy is healed from the boot image.
                let healed = heal_app_copy(path, Vec::new());
                if !healed.is_empty() {
                    return Ok(Some(healed));
                }
                return Err(SyscallError::EIO);
            }
            let mut reads = EXEC_READS.write();
            let entry = reads.entry(pid).or_insert_with(|| (path.into(), Vec::new()));
            entry.1.extend_from_slice(&data);
            if data.len() < chunk {
                let bytes = reads.remove(&pid).unwrap().1; // short read => EOF
                drop(reads);
                Ok(Some(heal_app_copy(path, bytes)))
            } else {
                Ok(None) // more chunks remain
            }
        }
    }
}

/// `/Applications` binaries on fsd are copies of the resident (boot-image) ones,
/// re-seeded whenever the build changes. The seed is fire-and-forget, so a copy
/// can be left truncated (a full volume, an fsd crash mid-seed) while the
/// manifest stamp already says it is current. If the fsd bytes differ from the
/// resident image, run the resident image and queue a rewrite of the fsd copy.
fn heal_app_copy(path: &str, bytes: Vec<u8>) -> Vec<u8> {
    if !path.starts_with("/Applications/") {
        return bytes;
    }
    let resident = {
        let fs = FILESYSTEM.lock();
        match fs.read_file(path) {
            Ok(r) if r != bytes.as_slice() => r.to_vec(),
            _ => return bytes,
        }
    };
    if crate::kernel::exec_sig::verify(path, &resident) != crate::kernel::exec_sig::Verdict::Verified {
        return bytes;
    }
    crate::serial_println!(
        "[pivot] {}: fsd copy is stale or damaged ({} of {} bytes); running the boot image and repairing it",
        path, bytes.len(), resident.len()
    );
    let (dir, name) = path.rsplit_once('/').unwrap_or(("/", path));
    let info = { FILESYSTEM.lock().read_dir(dir).unwrap_or_default() }
        .into_iter()
        .find(|e| e.name == name);
    let (uid, gid, mode) = info.map(|e| (e.owner_uid, e.owner_gid, e.mode as u32)).unwrap_or((0, 0, 0o755));
    super::fsd::seed_unlink(path);
    super::fsd::seed_write_owned(path, &resident, uid, gid, mode);
    resident
}

/// Drop any partial exec-read accumulator for a dying process.
pub fn release_exec_read(pid: ProcessId) {
    EXEC_READS.write().remove(&pid);
}

/// fsd signals it is mounted and serving (`SYS_FS_READY`). The kernel performs the
/// boot-fs pivot: non-boot-critical resident subtrees are seeded into fsd and routed
/// to it. Idempotent across fsd restarts (the seed runs once; the mount persists).
pub(super) fn sys_fs_ready(pid: ProcessId, fresh: u64) -> SyscallResult {
    crate::kernel::security::check_permission(pid, Capability::HW_BLOCK)?;
    use core::sync::atomic::{AtomicBool, Ordering};
    static PIVOTED: AtomicBool = AtomicBool::new(false);
    if PIVOTED.swap(true, Ordering::SeqCst) {
        return Ok(0); // already pivoted (fsd restarted) — mounts/disk already in place
    }
    let seed = fresh != 0;
    crate::serial_println!(
        "[pivot] fsd ready ({}) — handing off the Data volume (/Users, /Volumes) to Ring-3",
        if seed { "fresh format: seeding" } else { "remount: data on disk" }
    );
    // Route /Volumes, /Users, /Applications to fsd. On a fresh format their resident
    // contents are seeded in first (FIFO-ahead of any later user request); on a
    // remount the data is already persisted, so seeding is skipped (re-seeding ~1 MiB
    // of app binaries every boot would be prohibitively slow).
    //
    // Exception: /Applications binaries are part of the OS image and are verified
    // against the *current* kernel's signature manifest at exec time. If the kernel
    // was rebuilt since the on-disk copies were seeded, every app would be blocked
    // with "[sig] BLOCK Mismatch" — so the manifest digest is persisted in mikrofs
    // and a mismatch forces a one-time re-seed of /Applications on remount.
    let stamp = crate::kernel::exec_sig::manifest_digest();
    let stamp_fresh = crate::servers::mikrofs::read_file(EXEC_STAMP_DISK)
        .map(|b| b.as_slice() == &stamp[..])
        .unwrap_or(false);
    for &tree in PIVOT_TREES.iter() {
        pivot_to_fsd(tree, seed);
    }
    // A volume seeded by an older kernel still holds /Applications copies:
    // delete them once (fire-and-forget, after the pivots above).
    if !seed && !crate::servers::mikrofs::exists(APPS_UNSEEDED_DISK) {
        let names: Vec<alloc::string::String> = {
            FILESYSTEM.lock().read_dir("/Applications").unwrap_or_default().into_iter().map(|e| e.name).collect()
        };
        for name in &names {
            super::fsd::seed_unlink(&format!("/Applications/{}", name));
        }
        super::fsd::seed_unlink("/Applications");
        if !crate::servers::mikrofs::exists("etc") {
            let _ = crate::servers::mikrofs::create_dir("etc");
        }
        let _ = crate::servers::mikrofs::create_file(APPS_UNSEEDED_DISK);
        crate::serial_println!("[pivot] removed {} stale /Applications copies from fsd", names.len());
    }
    let _ = stamp_fresh;
    if !stamp_fresh {
        if !crate::servers::mikrofs::exists("etc") {
            let _ = crate::servers::mikrofs::create_dir("etc");
        }
        if !crate::servers::mikrofs::exists(EXEC_STAMP_DISK) {
            let _ = crate::servers::mikrofs::create_file(EXEC_STAMP_DISK);
        }
        if let Err(e) = crate::servers::mikrofs::write_file(EXEC_STAMP_DISK, &stamp) {
            crate::serial_println!("[pivot] warning: exec manifest stamp not persisted: {}", e);
        }
    }
    // exec-from-fsd check binary: a resident tool copied onto an fsd-served path
    // (/Library) so launching it forces the loader to read its ELF back out of fsd.
    if seed {
        if let Some(bytes) = { FILESYSTEM.lock().read_file("/System/bin/uname").ok().map(|b| b.to_vec()) } {
            super::fsd::seed_write("/Library/uname", &bytes);
            crate::serial_println!("[pivot] seeded /Library/uname ({} bytes) for exec-from-fsd", bytes.len());
        }
    }
    Ok(0)
}

fn advance_fd_offset(pid: ProcessId, fd: i32, new_offset: usize) {
    let mut tables = FD_TABLES.lock();
    if let Some(table) = tables.get_mut(&pid) {
        if let Ok(desc) = table.get_mut(fd) {
            if let Ok(state) = desc.as_file_mut() {
                state.offset = new_offset;
            }
        }
    }
}

// ── fsd permission model (C-10) ───────────────────────────────────────────
//
// Every fsd-served path goes through `sandbox_check` and a DAC check BEFORE
// the operation is forwarded: the kernel STATs the path (and for create /
// remove its parent) over the RPC transport, then judges the caller's
// effective uid/gid/groups against the owner and mode fsd reports (FSD2 v4
// inodes store them; older inodes default to root 0644/0755, inheriting the
// owner of the nearest ancestor that has one). Mount roots are synthetic:
// the shared data-volume roots are root-owned 01777 (anyone may create,
// only the owner may remove — sticky), /Users and /Applications root 0755.

use super::fsd::{FsdMeta, FS_ETIMEDOUT};

/// Map an fsd reply status to a syscall error (`default` for the rest).
fn fsd_status_err(status: i64, default: SyscallError) -> SyscallError {
    match status {
        FS_ETIMEDOUT => SyscallError::ETIMEDOUT,
        -5 => SyscallError::EIO,
        -2 => SyscallError::ENOENT,
        -13 => SyscallError::EACCES,
        -17 => SyscallError::EEXIST,
        -20 => SyscallError::ENOTDIR,
        -21 => SyscallError::EISDIR,
        -27 => SyscallError::EFBIG,
        -28 => SyscallError::EIO, // ENOSPC (no dedicated variant)
        -122 => SyscallError::EDQUOT,
        _ => default,
    }
}

/// Clear the per-caller STAT cache once an fsd syscall really finishes.
fn fsd_finish(pid: ProcessId, r: SyscallResult) -> SyscallResult {
    if !matches!(r, Ok(v) if v == super::SYS_RETRY) {
        super::fsd::meta_clear(pid);
    }
    r
}

/// Synthetic metadata of an fsd mount root (not an fsd inode).
fn fsd_root_meta(path: &str) -> FsdMeta {
    let mode = match path {
        "/Users" | "/Applications" => 0o755,
        _ => 0o1777,
    };
    FsdMeta { exists: true, is_dir: true, size: 0, mode, uid: 0, gid: 0 }
}

/// Metadata of `path`: `Ok(Some)` when known (from the cache or a finished
/// STAT), `Ok(None)` while the STAT is in flight (caller returns SYS_RETRY).
fn fsd_meta(pid: ProcessId, path: &str) -> Result<Option<FsdMeta>, SyscallError> {
    if fsd_is_root(path) {
        return Ok(Some(fsd_root_meta(path)));
    }
    if let Some(m) = super::fsd::meta_cached(pid, path) {
        return Ok(Some(m));
    }
    match super::fsd::fs_rpc(pid, super::fsd::FS_OP_STAT, path, 0, 0, &[]) {
        super::fsd::FsRpc::Pending => Ok(None),
        super::fsd::FsRpc::Done { status, data } => {
            if status < 0 && status != -2 {
                return Err(fsd_status_err(status, SyscallError::EIO));
            }
            let m = FsdMeta::from_stat(status, &data);
            super::fsd::meta_store(pid, path, m);
            Ok(Some(m))
        }
    }
}

fn parent_of(path: &str) -> &str {
    match path.rfind('/') {
        Some(0) | None => "/",
        Some(i) => &path[..i],
    }
}

/// Metadata of the nearest existing ancestor directory of `path` (fsd
/// creates missing intermediate directories itself, like `mkdir -p`).
fn fsd_existing_parent(pid: ProcessId, path: &str) -> Result<Option<FsdMeta>, SyscallError> {
    let mut p = parent_of(path);
    loop {
        if !fsd_serves(p) {
            return Ok(Some(fsd_root_meta("/Users"))); // outside the mount: root 0755
        }
        match fsd_meta(pid, p)? {
            None => return Ok(None),
            Some(m) if m.exists => {
                if !m.is_dir {
                    return Err(SyscallError::ENOTDIR);
                }
                return Ok(Some(m));
            }
            Some(_) => p = parent_of(p),
        }
    }
}

/// Caller's effective uid, gid and supplementary groups (None = no context).
fn fsd_cred(pid: ProcessId) -> Option<(u32, u32, Vec<u32>)> {
    crate::kernel::security::SECURITY
        .read()
        .get_context(pid)
        .map(|c| (c.euid as u32, c.egid as u32, c.groups.iter().map(|g| *g as u32).collect()))
}

/// Mode-bit check of the caller against an fsd inode (root bypasses).
fn fsd_dac(pid: ProcessId, path: &str, m: &FsdMeta, read: bool, write: bool, exec: bool) -> bool {
    let Some((uid, gid, groups)) = fsd_cred(pid) else { return false };
    let g = if gid == m.gid || groups.contains(&m.gid) { m.gid } else { gid };
    let ok = crate::kernel::users::FilePerm(m.mode).check(uid, g, m.uid, m.gid, read, write, exec);
    if !ok {
        crate::serial_println!(
            "[fsperm] DENY pid={} uid={} {}{}{} {} (fsd, mode {:o} owner {}:{})",
            pid, uid,
            if read { "r" } else { "" }, if write { "w" } else { "" }, if exec { "x" } else { "" },
            path, m.mode, m.uid, m.gid
        );
    }
    ok
}

/// May the caller remove `victim` from directory `dir` (w+x, plus the
/// sticky-bit owner rule)?
fn fsd_may_remove(pid: ProcessId, path: &str, dir: &FsdMeta, victim: &FsdMeta) -> bool {
    if !fsd_dac(pid, path, dir, false, true, true) {
        return false;
    }
    if dir.mode & 0o1000 == 0 {
        return true;
    }
    let uid = fsd_cred(pid).map_or(u32::MAX, |c| c.0);
    let ok = uid == 0 || uid == victim.uid || uid == dir.uid;
    if !ok {
        crate::serial_println!("[fsperm] DENY pid={} uid={} unlink {} (sticky dir, owner {})", pid, uid, path, victim.uid);
    }
    ok
}

/// stat() of an fsd path: kind, size and the owner/mode fsd stores.
fn fsd_stat(pid: ProcessId, path: &str, out_ptr: u64) -> SyscallResult {
    let r = fsd_meta(pid, path);
    let m = match r {
        Ok(None) => return Ok(super::SYS_RETRY),
        Ok(Some(m)) => m,
        Err(e) => {
            super::fsd::meta_clear(pid);
            return Err(e);
        }
    };
    super::fsd::meta_clear(pid);
    if !m.exists {
        return Err(SyscallError::ENOENT);
    }
    let stat = SysStat {
        file_type: if m.is_dir { 2 } else { 1 },
        mode: m.mode as u32,
        uid: m.uid,
        gid: m.gid,
        size: m.size,
        flags: 0,
        mtime: 0,
        atime: 0,
        ctime: 0,
    };
    copy_object_to_user(pid, out_ptr, &stat)?;
    Ok(0)
}

/// mkdir() of an fsd path → create a directory inode owned by the caller.
fn fsd_mkdir(pid: ProcessId, path: &str, mode: u32) -> SyscallResult {
    crate::kernel::security::check_permission(pid, Capability::FS_CREATE)?;
    sandbox_check(pid, path, true)?;
    let Some(m) = fsd_meta(pid, path)? else { return Ok(super::SYS_RETRY) };
    if m.exists {
        return if m.is_dir { Ok(0) } else { Err(SyscallError::EEXIST) };
    }
    let Some(parent) = fsd_existing_parent(pid, path)? else { return Ok(super::SYS_RETRY) };
    if !fsd_dac(pid, parent_of(path), &parent, false, true, true) {
        return Err(SyscallError::EACCES);
    }
    let mode = if mode & 0o7777 == 0 { 0o755 } else { mode & 0o7777 };
    match super::fsd::fs_rpc_mode(pid, super::fsd::FS_OP_MKDIR, path, mode as u64, 0, &[], mode) {
        super::fsd::FsRpc::Pending => Ok(super::SYS_RETRY),
        super::fsd::FsRpc::Done { status, .. } => {
            if status < 0 {
                return Err(fsd_status_err(status, SyscallError::EEXIST));
            }
            Ok(0)
        }
    }
}

/// open() of an fsd path → sandbox + DAC, ask fsd to open/create, then bind
/// a path-backed fd.
fn fsd_open(pid: ProcessId, path: &str, flags: i32) -> SyscallResult {
    if fsd_is_root(path) {
        return Err(SyscallError::EISDIR);
    }
    let (readable, writable) = match flags & O_ACCMODE {
        O_RDONLY => (true, false),
        O_WRONLY => (false, true),
        O_RDWR => (true, true),
        _ => return Err(SyscallError::EINVAL),
    };
    let create = flags & O_CREAT != 0;
    if readable {
        crate::kernel::security::check_permission(pid, Capability::FS_READ)?;
    }
    if writable {
        crate::kernel::security::check_permission(pid, Capability::FS_WRITE)?;
    }
    if create {
        crate::kernel::security::check_permission(pid, Capability::FS_CREATE)?;
    }
    sandbox_check(pid, path, writable || create)?;

    let Some(m) = fsd_meta(pid, path)? else { return Ok(super::SYS_RETRY) };
    if m.exists {
        if m.is_dir {
            return Err(SyscallError::EISDIR);
        }
        if !fsd_dac(pid, path, &m, readable, writable, false) {
            return Err(SyscallError::EACCES);
        }
    } else {
        if !create {
            return Err(SyscallError::ENOENT);
        }
        let Some(parent) = fsd_existing_parent(pid, path)? else { return Ok(super::SYS_RETRY) };
        if !fsd_dac(pid, parent_of(path), &parent, false, true, true) {
            return Err(SyscallError::EACCES);
        }
    }

    match super::fsd::fs_rpc_mode(pid, super::fsd::FS_OP_OPEN, path, flags as u64, 0, &[], 0o644) {
        super::fsd::FsRpc::Pending => Ok(super::SYS_RETRY),
        super::fsd::FsRpc::Done { status, .. } => {
            if status < 0 {
                return Err(fsd_status_err(status, SyscallError::ENOENT));
            }
            let desc = FileDescriptor::file(FileState {
                path: path.into(),
                offset: 0,
                readable,
                writable,
                append: flags & O_APPEND != 0,
            });
            let fd = {
                let mut tables = FD_TABLES.lock();
                let table = tables.entry(pid).or_insert_with(ProcessFdTable::new);
                table.alloc(desc)?
            };
            record_open_file(pid, fd, path);
            crate::serial_println!("[fsd-rpc] open {} -> fd {} (served by Ring-3 fsd)", path, fd);
            Ok(fd as i64)
        }
    }
}

/// read() from an fsd-backed fd (access was checked at open).
fn fsd_read(pid: ProcessId, path: &str, offset: usize, max_count: usize, buf_ptr: u64, fd: i32) -> SyscallResult {
    match super::fsd::fs_rpc(pid, super::fsd::FS_OP_READ, path, offset as u64, max_count as u64, &[]) {
        super::fsd::FsRpc::Pending => Ok(super::SYS_RETRY),
        super::fsd::FsRpc::Done { status, data } => {
            if status < 0 {
                return Err(fsd_status_err(status, SyscallError::EIO));
            }
            if data.is_empty() {
                return Ok(0);
            }
            copy_to_user(pid, buf_ptr, &data)?;
            advance_fd_offset(pid, fd, offset + data.len());
            Ok(data.len() as i64)
        }
    }
}

/// write() to an fsd-backed fd (access was checked at open).
fn fsd_write(pid: ProcessId, path: &str, offset: usize, data: &[u8], fd: i32) -> SyscallResult {
    match super::fsd::fs_rpc(pid, super::fsd::FS_OP_WRITE, path, offset as u64, data.len() as u64, data) {
        super::fsd::FsRpc::Pending => Ok(super::SYS_RETRY),
        super::fsd::FsRpc::Done { status, .. } => {
            if status < 0 {
                return Err(fsd_status_err(status, SyscallError::EIO));
            }
            let wrote = status as usize;
            advance_fd_offset(pid, fd, offset + wrote);
            Ok(wrote as i64)
        }
    }
}

/// chmod/chown of an fsd path: only the owner (or root) may change the mode
/// or the owner (FS_CHOWN was checked by the caller for chown).
fn fsd_setowner(pid: ProcessId, path: &str, owner: Option<(u32, u32)>, mode: Option<u16>) -> SyscallResult {
    if fsd_is_root(path) {
        return Err(SyscallError::EPERM);
    }
    let Some(m) = fsd_meta(pid, path)? else { return Ok(super::SYS_RETRY) };
    if !m.exists {
        return Err(SyscallError::ENOENT);
    }
    let uid = fsd_cred(pid).map_or(u32::MAX, |c| c.0);
    if uid != 0 && uid != m.uid {
        return Err(SyscallError::EPERM);
    }
    let (ouid, ogid) = owner.unwrap_or((m.uid, m.gid));
    let mut flags = 0u64;
    if owner.is_some() {
        flags |= super::fsd::SETOWNER_OWNER;
    }
    if mode.is_some() {
        flags |= super::fsd::SETOWNER_MODE;
    }
    let arg0 = ouid as u64 | ((ogid as u64) << 32);
    let arg1 = mode.unwrap_or(m.mode) as u64 | (flags << 16);
    match super::fsd::fs_rpc(pid, super::fsd::FS_OP_SETOWNER, path, arg0, arg1, &[]) {
        super::fsd::FsRpc::Pending => Ok(super::SYS_RETRY),
        super::fsd::FsRpc::Done { status, .. } => {
            if status < 0 {
                return Err(fsd_status_err(status, SyscallError::EIO));
            }
            Ok(0)
        }
    }
}

/// flock() of a `/fsd` path → advisory exclusive lock maintained by fsd.
pub(super) fn sys_flock(pid: ProcessId, path_ptr: u64, op: i32) -> SyscallResult {
    let raw = copy_c_string_from_user(pid, path_ptr, MAX_PATH_LEN)?;
    let path = resolve_path(pid, &raw);
    if !fsd_serves(&path) {
        return Ok(0); // advisory no-op for non-fsd paths
    }
    sandbox_check(pid, &path, false)?;
    match super::fsd::fs_rpc(pid, super::fsd::FS_OP_LOCK, &path, op as u64, 0, &[]) {
        super::fsd::FsRpc::Pending => Ok(super::SYS_RETRY),
        super::fsd::FsRpc::Done { status, .. } => {
            if status == -11 {
                return Err(SyscallError::EAGAIN); // already locked (would block)
            }
            if status < 0 {
                return Err(fsd_status_err(status, SyscallError::ENOENT));
            }
            Ok(0)
        }
    }
}

/// readdir() of an fsd directory — one entry per call (index-addressed),
/// matching the VFS path. Sandbox + r/x DAC on the directory when a listing
/// (re)starts.
fn fsd_readdir(pid: ProcessId, path: &str, index: u64, out_ptr: u64) -> SyscallResult {
    sandbox_check(pid, path, false)?;
    if index == 0 || !super::fsd::readdir_ok(pid, path) {
        super::fsd::set_readdir_ok(pid, None);
        let Some(m) = fsd_meta(pid, path)? else { return Ok(super::SYS_RETRY) };
        if !m.exists {
            return Err(SyscallError::ENOENT);
        }
        if !m.is_dir {
            return Err(SyscallError::ENOTDIR);
        }
        if !fsd_dac(pid, path, &m, true, false, true) {
            return Err(SyscallError::EACCES);
        }
        super::fsd::set_readdir_ok(pid, Some(path));
    }
    match super::fsd::fs_rpc(pid, super::fsd::FS_OP_READDIR, path, 0, index, &[]) {
        super::fsd::FsRpc::Pending => Ok(super::SYS_RETRY),
        super::fsd::FsRpc::Done { status, data } => {
            if status == FS_ETIMEDOUT {
                return Err(SyscallError::ETIMEDOUT);
            }
            if index == 0 {
                VOLUMES_END.lock().remove(&pid); // a listing (re)starts
            }
            if status <= 0 {
                if path == "/Volumes" {
                    return volumes_tail(pid, index, out_ptr); // + kernel-mounted volumes
                }
                return Ok(0); // end of directory
            }
            let mut dirent = SysDirEntry {
                name: [0; 128],
                file_type: 1, // Regular
                mode: 0o644, uid: 0, gid: 0, size: 0, flags: 0, reserved: 0,
            };
            let n = data.len().min(127);
            dirent.name[..n].copy_from_slice(&data[..n]);
            copy_object_to_user(pid, out_ptr, &dirent)?;
            Ok(1)
        }
    }
}

lazy_static! {
    /// Per caller: the index at which fsd's own `/Volumes` listing ended, so
    /// the kernel-mounted volumes (FAT, served by the VFS) can be appended
    /// after it at stable indices (Disk Utility / Files / the file dialog
    /// list /Volumes and must see them).
    static ref VOLUMES_END: spin::Mutex<alloc::collections::BTreeMap<ProcessId, u64>> =
        spin::Mutex::new(alloc::collections::BTreeMap::new());
}

/// `readdir("/Volumes", index)` past fsd's last entry: the kernel volumes.
fn volumes_tail(pid: ProcessId, index: u64, out_ptr: u64) -> SyscallResult {
    let end = *VOLUMES_END.lock().entry(pid).or_insert(index);
    if index < end {
        return Ok(0); // listing restarted mid-way: be conservative
    }
    // Straight from the mount table: a volume mounted after boot has no entry
    // in the resident /Volumes directory (that tree is served by fsd).
    let vols: Vec<(alloc::string::String, crate::servers::filesystem::FileInfo)> = {
        let fs = FILESYSTEM.lock();
        fs.list_mounts()
            .iter()
            .map(|m| m.mount_point.clone())
            .filter(|mp| parent_of(mp) == "/Volumes" && crate::servers::filesystem::is_kernel_volume_path(mp))
            .filter_map(|mp| fs.stat(&mp).ok().map(|info| (mp, info)))
            .collect()
    };
    match vols.into_iter().nth((index - end) as usize) {
        Some((mp, info)) => {
            let mut dirent = dir_entry_from_info(info);
            let name = mp.rsplit('/').next().unwrap_or("");
            dirent.name = [0; 128];
            fill_fixed(&mut dirent.name, name.as_bytes());
            copy_object_to_user(pid, out_ptr, &dirent)?;
            Ok(1)
        }
        None => {
            VOLUMES_END.lock().remove(&pid);
            Ok(0)
        }
    }
}

/// unlink() of an fsd path: sandbox + w/x on the parent (sticky rule).
fn fsd_unlink(pid: ProcessId, path: &str) -> SyscallResult {
    sandbox_check(pid, path, true)?;
    if fsd_is_root(path) {
        return Err(SyscallError::EPERM);
    }
    let Some(victim) = fsd_meta(pid, path)? else { return Ok(super::SYS_RETRY) };
    if !victim.exists {
        return Err(SyscallError::ENOENT);
    }
    let parent_path = parent_of(path);
    let Some(parent) = fsd_meta(pid, parent_path)? else { return Ok(super::SYS_RETRY) };
    let parent = if parent.exists { parent } else { fsd_root_meta("/Users") };
    if !fsd_may_remove(pid, path, &parent, &victim) {
        return Err(SyscallError::EACCES);
    }
    match super::fsd::fs_rpc(pid, super::fsd::FS_OP_UNLINK, path, 0, 0, &[]) {
        super::fsd::FsRpc::Pending => Ok(super::SYS_RETRY),
        super::fsd::FsRpc::Done { status, .. } => {
            if status < 0 {
                return Err(fsd_status_err(status, SyscallError::ENOENT));
            }
            Ok(0)
        }
    }
}

pub(super) fn sys_fstat(pid: ProcessId, fd: i32, out_ptr: u64) -> SyscallResult {
    crate::kernel::security::check_permission(pid, Capability::FS_READ)?;
    let path = {
        let tables = FD_TABLES.lock();
        let table = tables.get(&pid).ok_or(SyscallError::EBADF)?;
        table.get(fd)?.as_file()?.path.clone()
    };
    if fsd_serves(&path) {
        // Already sandbox/DAC-checked at open; stat only reports metadata.
        return fsd_stat(pid, &path, out_ptr);
    }
    copy_stat_to_user(pid, &path, out_ptr)
}

pub(super) fn sys_mkdir(pid: ProcessId, path_ptr: u64, mode: u32) -> SyscallResult {
    crate::kernel::security::check_permission(pid, Capability::FS_CREATE)?;
    let raw_path = copy_c_string_from_user(pid, path_ptr, MAX_PATH_LEN)?;
    let path = resolve_path(pid, &raw_path);
    if fsd_serves(&path) {
        return fsd_finish(pid, fsd_mkdir(pid, &path, mode));
    }
    sandbox_check(pid, &path, true)?;
    let (parent, name) = split_parent_name(&path)?;

    {
        let mut fs = FILESYSTEM.lock();
        fs.create_dir(&parent, &name).map_err(fs_error_to_syscall)?;
        let _ = fs.set_mode(&path, (mode as u16) & 0o777);
    }

    if is_persistent_path(&path) {
        sync_parent_dirs_to_disk(&path)?;
        sync_dir_to_disk(&path)?;
    }

    Ok(0)
}

pub(super) fn sys_rmdir(pid: ProcessId, path_ptr: u64) -> SyscallResult {
    crate::kernel::security::check_permission(pid, Capability::FS_DELETE)?;
    let raw_path = copy_c_string_from_user(pid, path_ptr, MAX_PATH_LEN)?;
    let path = resolve_path(pid, &raw_path);
    sandbox_check(pid, &path, true)?;

    {
        let mut fs = FILESYSTEM.lock();
        let info = fs.stat(&path).map_err(fs_error_to_syscall)?;
        if info.file_type != FileType::Directory && info.file_type != FileType::MountPoint {
            return Err(SyscallError::ENOTDIR);
        }
        fs.delete(&path).map_err(fs_error_to_syscall)?;
    }

    if is_persistent_path(&path) {
        let marker = format!("{}/.keep", path);
        let _ = remove_from_disk(&marker);
        remove_from_disk(&path)?;
    }

    Ok(0)
}

pub(super) fn sys_unlink(pid: ProcessId, path_ptr: u64) -> SyscallResult {
    crate::kernel::security::check_permission(pid, Capability::FS_DELETE)?;
    let raw_path = copy_c_string_from_user(pid, path_ptr, MAX_PATH_LEN)?;
    let path = resolve_path(pid, &raw_path);
    if fsd_serves(&path) {
        return fsd_finish(pid, fsd_unlink(pid, &path));
    }
    sandbox_check(pid, &path, true)?;
    let uid = process_uid(pid);

    // Hardlink-aware: a redirect deletion frees no data; deleting a canonical that
    // still has links promotes one (data survives). Capture the situation first.
    let (is_link, plan) = {
        let fs = FILESYSTEM.lock();
        (fs.is_hardlink(&path), fs.hardlink_promotion_plan(&path))
    };
    let freed = {
        let mut fs = FILESYSTEM.lock();
        let sz = fs.stat(&path).map(|s| s.size).unwrap_or(0);
        fs.delete(&path).map_err(fs_error_to_syscall)?; // performs RAM promotion
        sz
    };
    remove_from_disk(&path)?;

    // Mirror a promotion to disk: the promoted link becomes a real file, the rest
    // repoint to it.
    let promoted = plan.is_some();
    if let Some((promoted_path, content, others)) = plan {
        persist_promoted_file(&promoted_path, &content)?;
        for l in others {
            let canonical = FILESYSTEM.lock().canonical_path(&l);
            persist_hardlink(&l, &canonical)?;
        }
    }

    // Quota: only a deletion that actually frees the file's data credits bytes +
    // inode. Removing a hardlink (redirect) or a canonical whose data was promoted
    // frees nothing (POSIX: shared inode/blocks).
    if !is_link && !promoted {
        crate::servers::quota::add_usage(uid, 0, -1);
        crate::servers::quota::remove_usage(uid, freed);
    }
    Ok(0)
}

pub(super) fn sys_rename(pid: ProcessId, old_path_ptr: u64, new_path_ptr: u64) -> SyscallResult {
    crate::kernel::security::check_permission(pid, Capability::FS_DELETE)?;
    crate::kernel::security::check_permission(pid, Capability::FS_CREATE)?;
    let raw_old_path = copy_c_string_from_user(pid, old_path_ptr, MAX_PATH_LEN)?;
    let raw_new_path = copy_c_string_from_user(pid, new_path_ptr, MAX_PATH_LEN)?;
    let old_path = resolve_path(pid, &raw_old_path);
    let new_path = resolve_path(pid, &raw_new_path);
    sandbox_check(pid, &old_path, true)?;
    sandbox_check(pid, &new_path, true)?;

    {
        let mut fs = FILESYSTEM.lock();
        fs.rename(&old_path, &new_path).map_err(fs_error_to_syscall)?;
    }

    if is_persistent_path(&old_path) {
        remove_tree_from_disk(&old_path)?;
    }
    if is_persistent_path(&new_path) {
        remove_tree_from_disk(&new_path)?;
        sync_tree_to_disk(&new_path)?;
    }

    Ok(0)
}

/// Create a symbolic link `linkpath` → `target`. The target string is stored
/// verbatim (resolved lazily on access). Persisted to MikroFS with the symlink
/// flag so it survives reboot.
pub(super) fn sys_symlink(pid: ProcessId, target_ptr: u64, target_len: u64, link_ptr: u64, link_len: u64) -> SyscallResult {
    crate::kernel::security::check_permission(pid, Capability::FS_CREATE)?;
    let target = copy_string_from_user_len(pid, target_ptr, target_len, MAX_PATH_LEN)?;
    let raw_link = copy_string_from_user_len(pid, link_ptr, link_len, MAX_PATH_LEN)?;
    let link = resolve_path(pid, &raw_link);
    sandbox_check(pid, &link, true)?;

    let (parent, name) = split_parent_name(&link)?;
    {
        let mut fs = FILESYSTEM.lock();
        fs.create_symlink(&parent, &name, &target).map_err(fs_error_to_syscall)?;
    }
    persist_symlink(&link, &target)?;
    Ok(0)
}

/// Persist a symlink to MikroFS: store the target as the entry's data and mark
/// the entry as a symlink.
fn persist_symlink(link: &str, target: &str) -> Result<(), SyscallError> {
    let Some(disk_name) = disk_name_for_path(link) else {
        return Ok(());
    };
    sync_parent_dirs_to_disk(link)?;
    if !crate::servers::mikrofs::exists(&disk_name) {
        crate::servers::mikrofs::create_file(&disk_name).map_err(|_| SyscallError::EIO)?;
    }
    crate::servers::mikrofs::write_file(&disk_name, target.as_bytes()).map_err(|_| SyscallError::EIO)?;
    crate::servers::mikrofs::set_symlink(&disk_name, true).map_err(|_| SyscallError::EIO)?;
    Ok(())
}

/// Create a hardlink `link` to an existing regular file `target`. Both names
/// then share the canonical node's content (edits visible through either).
pub(super) fn sys_link(pid: ProcessId, target_ptr: u64, target_len: u64, link_ptr: u64, link_len: u64) -> SyscallResult {
    crate::kernel::security::check_permission(pid, Capability::FS_CREATE)?;
    let raw_target = copy_string_from_user_len(pid, target_ptr, target_len, MAX_PATH_LEN)?;
    let raw_link = copy_string_from_user_len(pid, link_ptr, link_len, MAX_PATH_LEN)?;
    let target = resolve_path(pid, &raw_target);
    let link = resolve_path(pid, &raw_link);
    sandbox_check(pid, &target, false)?;
    sandbox_check(pid, &link, true)?;

    let (parent, name) = split_parent_name(&link)?;
    let canonical = {
        let mut fs = FILESYSTEM.lock();
        fs.create_hardlink(&parent, &name, &target).map_err(fs_error_to_syscall)?;
        fs.canonical_path(&link)
    };
    persist_hardlink(&link, &canonical)?;
    Ok(0)
}

/// Persist a hardlink to MikroFS: store the canonical path as the entry's data
/// and mark the entry as a hardlink (mirrors `persist_symlink`).
fn persist_hardlink(link: &str, canonical: &str) -> Result<(), SyscallError> {
    let Some(disk_name) = disk_name_for_path(link) else {
        return Ok(());
    };
    sync_parent_dirs_to_disk(link)?;
    if !crate::servers::mikrofs::exists(&disk_name) {
        crate::servers::mikrofs::create_file(&disk_name).map_err(|_| SyscallError::EIO)?;
    }
    crate::servers::mikrofs::write_file(&disk_name, canonical.as_bytes()).map_err(|_| SyscallError::EIO)?;
    crate::servers::mikrofs::set_hardlink(&disk_name, true).map_err(|_| SyscallError::EIO)?;
    Ok(())
}

/// After a hardlink promotion, rewrite the promoted name on disk as a normal
/// content-bearing file (clear the hardlink pointer flag, store its content).
fn persist_promoted_file(path: &str, content: &[u8]) -> Result<(), SyscallError> {
    let Some(disk_name) = disk_name_for_path(path) else {
        return Ok(());
    };
    if !crate::servers::mikrofs::exists(&disk_name) {
        crate::servers::mikrofs::create_file(&disk_name).map_err(|_| SyscallError::EIO)?;
    }
    crate::servers::mikrofs::write_file(&disk_name, content).map_err(|_| SyscallError::EIO)?;
    crate::servers::mikrofs::set_hardlink(&disk_name, false).map_err(|_| SyscallError::EIO)?;
    Ok(())
}

/// Read a symlink's target into a user buffer (does NOT follow the link).
/// Returns the number of bytes written.
pub(super) fn sys_readlink(pid: ProcessId, path_ptr: u64, buf_ptr: u64, buf_len: u64) -> SyscallResult {
    let raw_path = copy_c_string_from_user(pid, path_ptr, MAX_PATH_LEN)?;
    let path = resolve_path(pid, &raw_path);
    // Don't disclose a symlink's target to a process whose sandbox forbids the
    // link path (prevents path probing outside the sandbox namespace).
    sandbox_check(pid, &path, false)?;
    let target = {
        let fs = FILESYSTEM.lock();
        fs.read_link(&path).map_err(fs_error_to_syscall)?
    };
    let bytes = target.as_bytes();
    let n = core::cmp::min(bytes.len(), buf_len as usize);
    if n > 0 {
        copy_to_user(pid, buf_ptr, &bytes[..n])?;
    }
    Ok(n as i64)
}

pub(super) fn sys_readdir(pid: ProcessId, path_ptr: u64, index: u64, out_ptr: u64) -> SyscallResult {
    crate::kernel::security::check_permission(pid, Capability::FS_READ)?;
    let raw_path = copy_c_string_from_user(pid, path_ptr, MAX_PATH_LEN)?;
    let path = resolve_path(pid, &raw_path);
    if fsd_serves(&path) {
        return fsd_finish(pid, fsd_readdir(pid, &path, index, out_ptr));
    }
    sandbox_check(pid, &path, false)?;
    let entry = {
        let fs = FILESYSTEM.lock();
        let entries = fs.read_dir(&path).map_err(fs_error_to_syscall)?;
        entries.get(index as usize).cloned()
    };

    match entry {
        Some(info) => {
            let dirent = dir_entry_from_info(info);
            copy_object_to_user(pid, out_ptr, &dirent)?;
            Ok(1)
        }
        None => Ok(0),
    }
}

pub(super) fn sys_chdir(pid: ProcessId, path_ptr: u64) -> SyscallResult {
    let raw_path = copy_c_string_from_user(pid, path_ptr, MAX_PATH_LEN)?;
    let path = resolve_path(pid, &raw_path);
    sandbox_check(pid, &path, false)?;
    {
        let fs = FILESYSTEM.lock();
        let info = fs.stat(&path).map_err(fs_error_to_syscall)?;
        if info.file_type != FileType::Directory && info.file_type != FileType::MountPoint {
            return Err(SyscallError::ENOTDIR);
        }
        fs.read_dir(&path).map_err(fs_error_to_syscall)?;
    }
    PROCESS_CWDS.lock().insert(pid, path);
    Ok(0)
}

pub(super) fn sys_getcwd(pid: ProcessId, buf_ptr: u64, size: u64) -> SyscallResult {
    if size == 0 {
        return Err(SyscallError::EINVAL);
    }
    let cwd = cwd_for_pid(pid);
    let bytes = cwd.as_bytes();
    if bytes.len() + 1 > size as usize {
        return Err(SyscallError::EINVAL);
    }
    let mut out = Vec::new();
    out.extend_from_slice(bytes);
    out.push(0);
    copy_to_user(pid, buf_ptr, &out)?;
    Ok(bytes.len() as i64)
}

pub(super) fn sys_chmod(pid: ProcessId, path_ptr: u64, mode: u32) -> SyscallResult {
    // Changing a file's mode is a privileged metadata write — gate it like the
    // other mutating FS calls (previously this was unchecked, letting any
    // process flip permission bits on any file).
    crate::kernel::security::check_permission(pid, Capability::FS_WRITE)?;
    let raw_path = copy_c_string_from_user(pid, path_ptr, MAX_PATH_LEN)?;
    let path = resolve_path(pid, &raw_path);
    sandbox_check(pid, &path, true)?;
    if fsd_serves(&path) {
        return fsd_finish(pid, fsd_setowner(pid, &path, None, Some((mode & 0o7777) as u16)));
    }
    {
        let mut fs = FILESYSTEM.lock();
        fs.set_mode(&path, (mode as u16) & 0o777)
            .map_err(fs_error_to_syscall)?;
    }
    sync_attrs_to_disk(&path)?;
    bump_ctime(&path); // metadata change advances status-change time
    Ok(0)
}

/// Advance the on-disk status-change time after a metadata change (no-op for
/// non-persistent paths).
fn bump_ctime(path: &str) {
    if let Some(disk_name) = disk_name_for_path(path) {
        let now = crate::drivers::rtc::unix_secs() as u32;
        let _ = crate::servers::mikrofs::touch_ctime(&disk_name, now);
    }
}

pub(super) fn sys_chown(pid: ProcessId, path_ptr: u64, uid: u32, gid: u32) -> SyscallResult {
    crate::kernel::security::check_permission(pid, Capability::FS_CHOWN)?;
    let raw_path = copy_c_string_from_user(pid, path_ptr, MAX_PATH_LEN)?;
    let path = resolve_path(pid, &raw_path);
    sandbox_check(pid, &path, true)?;
    if fsd_serves(&path) {
        return fsd_finish(pid, fsd_setowner(pid, &path, Some((uid, gid)), None));
    }
    {
        let mut fs = FILESYSTEM.lock();
        fs.set_owner(&path, uid, gid).map_err(fs_error_to_syscall)?;
    }
    bump_ctime(&path); // metadata change advances status-change time
    Ok(0)
}

pub(super) fn sys_gettime() -> SyscallResult {
    // Wall-clock seconds since the Unix epoch (real CMOS RTC + settime offset).
    Ok(crate::drivers::rtc::unix_secs() as i64)
}

/// `settime(unix_seconds)` — set the wall clock (root only). Recorded as a
/// software offset over the CMOS clock; subsequent `gettime` reflect it.
pub(super) fn sys_settime(pid: ProcessId, secs: u64) -> SyscallResult {
    // Privileged: only root may move the system clock (it affects every
    // process's timestamps, mtimes, and time-based logic).
    if process_uid(pid) != 0 {
        return Err(SyscallError::EPERM);
    }
    crate::drivers::rtc::set_unix_secs(secs);
    Ok(0)
}


/// `statfs(out_ptr)` — capacity report for the persistent disk (see
/// `mikro_abi::StatFs`). Read-only and ungated: it exposes only aggregate
/// sizes and an entry count, no names. Used by Settings → Storage.
pub(super) fn sys_statfs(pid: ProcessId, out_ptr: u64) -> SyscallResult {
    const SECTOR: u64 = 512;
    let total_sectors = crate::drivers::blockdev::sys_sector_count();
    let mut out = mikro_abi::StatFs::zeroed();
    if total_sectors > 0 {
        let entries = crate::servers::mikrofs::list_entries_with_attrs();
        let data: u64 = entries
            .iter()
            .filter(|e| !e.is_dir)
            .map(|e| (e.size + SECTOR - 1) / SECTOR * SECTOR)
            .sum();
        let (fsd_lo, fsd_hi) = crate::drivers::ata::fsd_partition();
        // Boot area, quota, superblock, file table(s) and the journal.
        let meta = crate::servers::mikrofs::reserved_sectors();
        let reserved = ((meta + (fsd_hi - fsd_lo)) * SECTOR).min(total_sectors * SECTOR);
        out.total_bytes = total_sectors * SECTOR;
        out.reserved_bytes = reserved;
        out.used_bytes = (data + reserved).min(out.total_bytes);
        out.free_bytes = out.total_bytes - out.used_bytes;
        out.files = entries.len() as u32;
        out.block_size = SECTOR as u32;
    }
    copy_object_to_user(pid, out_ptr, &out)?;
    Ok(0)
}
