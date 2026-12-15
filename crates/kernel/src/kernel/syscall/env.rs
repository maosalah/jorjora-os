//! Process environment, in-place exec, spawn-with-env, service notifications
//! and close-on-exec (syscalls 300-305).
//!
//! # Environment
//! Every process owns an environment block: NUL-terminated `KEY=VALUE`
//! entries, at most [`ENV_MAX_BYTES`]. The block lives in the kernel (keyed by
//! pid) so `libmikro::getenv` works without the program having to capture the
//! `envp` its `_start` received, and so children inherit it by default: `spawn`,
//! `spawn_ex` (env_len 0), `term_spawn*`, `fork` and `exec` copy the parent's
//! block. It is ALSO placed on the new image's initial stack (SysV `envp`
//! after argv's NULL) for programs that want the classic layout.
//!
//! # exec in place
//! `execve` replaces the caller's image (`elf::exec_replace_image`) keeping
//! its pid, parent/pgid, credentials (re-derived exactly like a spawned child
//! of itself, so per-binary capability grants follow the NEW binary), cwd and
//! fd table minus close-on-exec descriptors. Binaries on fsd-served paths are
//! streamed from the Ring-3 fsd across SYS_RETRY like `spawn`. The new user
//! RIP/RSP are handed to the syscall return path through [`take_exec_resume`]
//! because the entry stub returns through its own register frame.

use alloc::collections::BTreeMap;
use alloc::string::String;
use alloc::vec::Vec;
use core::sync::atomic::{AtomicUsize, Ordering};
use spin::Mutex;

use crate::kernel::scheduler::ProcessId;
use crate::kernel::security::Capability;
use crate::servers::filesystem::FILESYSTEM;

use super::abi::{SyscallError, SyscallResult, MAX_PATH_LEN};
use super::copy::{copy_from_user, copy_to_user};
use super::path::{inherit_process_cwd, resolve_path};
use super::{fs_error_to_syscall, sandbox_check};

pub use mikro_abi::ENV_MAX_BYTES;

/// Maximum NUL-separated argv bytes for `execve` / `spawn_ex`.
const ARGV_MAX_BYTES: usize = 4096;

/// Default environment for processes started by the kernel (services, init).
const DEFAULT_ENV: &[&str] = &["PATH=/System/bin", "HOME=/", "LANG=C.UTF-8", "TERM=vt100"];

static ENVIRON: Mutex<BTreeMap<ProcessId, Vec<u8>>> = Mutex::new(BTreeMap::new());

/// Validate and normalise a raw block: every non-empty entry must be valid
/// UTF-8 of the form `KEY=VALUE` with a non-empty key free of `=`; the result
/// is the entries each terminated by one NUL. Later duplicates of a key win.
fn normalize(raw: &[u8]) -> Result<Vec<u8>, SyscallError> {
    if raw.len() > ENV_MAX_BYTES {
        return Err(SyscallError::E2BIG);
    }
    let mut entries: Vec<&[u8]> = Vec::new();
    for part in raw.split(|&b| b == 0) {
        if part.is_empty() {
            continue;
        }
        core::str::from_utf8(part).map_err(|_| SyscallError::EINVAL)?;
        let eq = part.iter().position(|&b| b == b'=').ok_or(SyscallError::EINVAL)?;
        if eq == 0 {
            return Err(SyscallError::EINVAL);
        }
        let key = &part[..eq];
        entries.retain(|e| !(e.len() > eq && &e[..eq] == key && e[eq] == b'='));
        entries.push(part);
    }
    let mut out = Vec::new();
    for e in entries {
        out.extend_from_slice(e);
        out.push(0);
    }
    Ok(out)
}

fn default_block() -> Vec<u8> {
    let mut out = Vec::new();
    for e in DEFAULT_ENV {
        out.extend_from_slice(e.as_bytes());
        out.push(0);
    }
    out
}

/// The caller's block (empty if it never had one).
pub fn block_of(pid: ProcessId) -> Vec<u8> {
    ENVIRON.lock().get(&pid).cloned().unwrap_or_default()
}

/// The block as `KEY=VALUE` strings (for the initial stack's `envp`).
pub fn entries_of_block(block: &[u8]) -> Vec<String> {
    block
        .split(|&b| b == 0)
        .filter(|e| !e.is_empty())
        .map(|e| String::from_utf8_lossy(e).into_owned())
        .collect()
}

pub fn entries_of(pid: ProcessId) -> Vec<String> {
    entries_of_block(&block_of(pid))
}

/// Value of `key` in `pid`'s environment.
pub fn get_var(pid: ProcessId, key: &str) -> Option<String> {
    let block = block_of(pid);
    for e in block.split(|&b| b == 0) {
        if e.len() > key.len() && &e[..key.len()] == key.as_bytes() && e[key.len()] == b'=' {
            return Some(String::from_utf8_lossy(&e[key.len() + 1..]).into_owned());
        }
    }
    None
}

/// Give `child` a copy of `parent`'s environment (no-op if the parent has none).
pub fn inherit(parent: ProcessId, child: ProcessId) {
    let mut map = ENVIRON.lock();
    if let Some(b) = map.get(&parent).cloned() {
        map.insert(child, b);
    }
}

/// Install the kernel default environment (services, init).
pub fn set_default(pid: ProcessId) {
    ENVIRON.lock().insert(pid, default_block());
}

/// Install `block` (NUL-terminated `KEY=VALUE` entries) as `pid`'s environment.
pub fn set_block(pid: ProcessId, block: Vec<u8>) {
    ENVIRON.lock().insert(pid, block);
}

/// Drop a dead process's environment (exit path).
pub fn release(pid: ProcessId) {
    ENVIRON.lock().remove(&pid);
    EXEC_RESUME.lock().remove(&pid);
}

// ── exec resume hand-off ─────────────────────────────────────────────────────

static EXEC_RESUME: Mutex<BTreeMap<ProcessId, (u64, u64)>> = Mutex::new(BTreeMap::new());
static EXEC_PENDING: AtomicUsize = AtomicUsize::new(0);

/// Called by the syscall return path: if `tid` just exec'd in place, the user
/// `(rip, rsp)` the syscall must return to. One atomic load when idle.
pub fn take_exec_resume(tid: ProcessId) -> Option<(u64, u64)> {
    if EXEC_PENDING.load(Ordering::Acquire) == 0 {
        return None;
    }
    let r = EXEC_RESUME.lock().remove(&tid);
    if r.is_some() {
        EXEC_PENDING.fetch_sub(1, Ordering::AcqRel);
    }
    r
}

// ── Helpers ──────────────────────────────────────────────────────────────────

/// Split a NUL-separated argv buffer.
fn parse_argv(pid: ProcessId, ptr: u64, len: u64) -> Result<Vec<String>, SyscallError> {
    if len as usize > ARGV_MAX_BYTES {
        return Err(SyscallError::E2BIG);
    }
    let raw = copy_from_user(pid, ptr, len as usize, ARGV_MAX_BYTES)?;
    let mut args = Vec::new();
    for part in raw.split(|&b| b == 0) {
        if part.is_empty() {
            continue;
        }
        args.push(String::from(core::str::from_utf8(part).map_err(|_| SyscallError::EINVAL)?));
    }
    if args.is_empty() {
        return Err(SyscallError::EINVAL);
    }
    Ok(args)
}

/// `env_len == 0` → None (inherit); otherwise the validated block.
fn parse_env(pid: ProcessId, ptr: u64, len: u64) -> Result<Option<Vec<u8>>, SyscallError> {
    if len == 0 {
        return Ok(None);
    }
    if len as usize > ENV_MAX_BYTES {
        return Err(SyscallError::E2BIG);
    }
    let raw = copy_from_user(pid, ptr, len as usize, ENV_MAX_BYTES)?;
    normalize(&raw).map(Some)
}

/// Resolve a program name: anything containing `/` is a path (relative to the
/// cwd); a bare name is searched in the caller's `PATH` (default
/// `/System/bin`), falling back to the cwd.
fn resolve_program(pid: ProcessId, prog: &str) -> String {
    if prog.contains('/') {
        return resolve_path(pid, prog);
    }
    let path_var = get_var(pid, "PATH").unwrap_or_else(|| String::from("/System/bin"));
    {
        let fs = FILESYSTEM.lock();
        for dir in path_var.split(':').filter(|d| d.starts_with('/')) {
            let cand = alloc::format!("{}/{}", dir.trim_end_matches('/'), prog);
            if fs.exists(&cand) {
                return cand;
            }
        }
    }
    resolve_path(pid, prog)
}

/// Read an executable for `pid` after the exec-permission checks. `Ok(None)` =
/// an fsd-backed read is still in flight (return SYS_RETRY).
fn load_executable(pid: ProcessId, path: &str) -> Result<Option<Vec<u8>>, SyscallError> {
    sandbox_check(pid, path, false)?;
    let data = if super::fs::fsd_serves(path) {
        match super::fs::fsd_read_file_full(pid, path)? {
            Some(bytes) => bytes,
            None => return Ok(None),
        }
    } else {
        crate::kernel::executor::check_exec_permission_for(pid, path)
            .map_err(|_| SyscallError::EACCES)?;
        let fs = FILESYSTEM.lock();
        fs.read_file(path).map_err(fs_error_to_syscall)?.to_vec()
    };
    if !crate::kernel::elf::is_elf(&data) {
        return Err(SyscallError::ENOEXEC);
    }
    Ok(Some(data))
}

/// RBAC gate shared with `spawn`: an `/Applications/*` program launched in a
/// logged-in session needs the user's role to meet the app's minimum role.
fn rbac_check(path: &str) -> Result<(), SyscallError> {
    if path.starts_with("/Applications/") {
        if let Some((_, _, role)) = crate::kernel::users::authenticated_identity() {
            let need = crate::kernel::security::app_min_role(path);
            if role < need {
                crate::serial_println!(
                    "[rbac] deny exec {}: role {} < required {}",
                    path, role.as_str(), need.as_str()
                );
                return Err(SyscallError::EPERM);
            }
        }
    }
    Ok(())
}

// ── Syscalls ─────────────────────────────────────────────────────────────────

/// SYS_ENV_GET(buf, len) → block size; copies min(len, size) bytes.
pub(super) fn sys_env_get(pid: ProcessId, buf: u64, len: u64) -> SyscallResult {
    let block = block_of(pid);
    if buf != 0 && len != 0 {
        let n = block.len().min(len as usize);
        if n > 0 {
            copy_to_user(pid, buf, &block[..n])?;
        }
    }
    Ok(block.len() as i64)
}

/// SYS_ENV_SET(buf, len): replace the caller's environment.
pub(super) fn sys_env_set(pid: ProcessId, buf: u64, len: u64) -> SyscallResult {
    if len as usize > ENV_MAX_BYTES {
        return Err(SyscallError::E2BIG);
    }
    let block = if len == 0 {
        Vec::new()
    } else {
        normalize(&copy_from_user(pid, buf, len as usize, ENV_MAX_BYTES)?)?
    };
    set_block(pid, block);
    Ok(0)
}

/// SYS_FD_CLOEXEC(fd, op): 0 clear, 1 set, 2 query.
pub(super) fn sys_fd_cloexec(pid: ProcessId, fd: u64, op: u64) -> SyscallResult {
    let fd = fd as i64 as i32;
    let mut tables = super::fd::FD_TABLES.lock();
    let table = tables.get_mut(&pid).ok_or(SyscallError::EBADF)?;
    if !table.is_open(fd) {
        return Err(SyscallError::EBADF);
    }
    match op {
        0 => {
            table.cloexec.remove(&fd);
            Ok(0)
        }
        1 => {
            table.cloexec.insert(fd);
            Ok(0)
        }
        2 => Ok(table.cloexec.contains(&fd) as i64),
        _ => Err(SyscallError::EINVAL),
    }
}

/// SYS_SVC_NOTIFY(kind): readiness / watchdog / stopping notifications.
pub(super) fn sys_svc_notify(pid: ProcessId, kind: u64) -> SyscallResult {
    if crate::kernel::serviced::notify(pid, kind) {
        Ok(0)
    } else {
        Err(SyscallError::ESRCH)
    }
}

/// SYS_SPAWN_EX(argv, argv_len, env, env_len) → child pid.
pub(super) fn sys_spawn_ex(pid: ProcessId, argv_ptr: u64, argv_len: u64, env_ptr: u64, env_len: u64) -> SyscallResult {
    let mut argv = parse_argv(pid, argv_ptr, argv_len)?;
    let env = parse_env(pid, env_ptr, env_len)?;
    let prog = argv.remove(0);
    if prog.len() > MAX_PATH_LEN {
        return Err(SyscallError::E2BIG);
    }
    let path = resolve_program(pid, &prog);

    crate::kernel::security::check_permission(pid, Capability::FS_EXEC)?;
    crate::kernel::security::check_permission(pid, Capability::PROC_CREATE)?;
    rbac_check(&path)?;
    let Some(data) = load_executable(pid, &path)? else {
        return Ok(super::SYS_RETRY);
    };

    let block = env.unwrap_or_else(|| block_of(pid));
    match crate::kernel::elf::create_process_env(&path, &data, argv, &entries_of_block(&block)) {
        Ok(child) => {
            inherit_process_cwd(pid, child);
            crate::kernel::security::SECURITY.write().register_inherited(pid, child, &path);
            set_block(child, block);
            crate::serial_println!("[syscall] spawn_ex: pid={} launched {} as pid={}", pid, path, child);
            Ok(child as i64)
        }
        Err(_) => Err(SyscallError::ENOEXEC),
    }
}

/// SYS_EXECVE(argv, argv_len, env, env_len): replace the caller in place.
pub(super) fn sys_execve(pid: ProcessId, argv_ptr: u64, argv_len: u64, env_ptr: u64, env_len: u64) -> SyscallResult {
    let argv = parse_argv(pid, argv_ptr, argv_len)?;
    let env = parse_env(pid, env_ptr, env_len)?;
    exec_in_place(pid, argv, env)
}

/// Legacy SYS_EXEC(path): in-place exec with argv = [path] and the current env.
pub(super) fn sys_exec_path(pid: ProcessId, raw_path: String) -> SyscallResult {
    exec_in_place(pid, alloc::vec![raw_path], None)
}

fn exec_in_place(pid: ProcessId, mut argv: Vec<String>, env: Option<Vec<u8>>) -> SyscallResult {
    // The image belongs to the whole process: only its main thread may replace
    // it, and only while no sibling thread is still running on the old image.
    if super::thread::caller_tid(pid) != pid {
        return Err(SyscallError::EINVAL);
    }
    let siblings = crate::kernel::process::PROCESS_MANAGER
        .lock()
        .live_threads(pid)
        .into_iter()
        .filter(|&t| t != pid)
        .count();
    if siblings > 0 {
        return Err(SyscallError::EBUSY);
    }

    let prog = argv.remove(0);
    if prog.len() > MAX_PATH_LEN {
        return Err(SyscallError::E2BIG);
    }
    let path = resolve_program(pid, &prog);
    crate::kernel::security::check_permission(pid, Capability::FS_EXEC)?;
    rbac_check(&path)?;
    let Some(data) = load_executable(pid, &path)? else {
        return Ok(super::SYS_RETRY);
    };

    let block = env.unwrap_or_else(|| block_of(pid));
    let mut full_argv = alloc::vec![path.clone()];
    full_argv.extend(argv);
    let image = crate::kernel::elf::exec_replace_image(pid, &path, &data, full_argv, &entries_of_block(&block))
        .map_err(|_| SyscallError::ENOEXEC)?;

    // Past the point of no return: the old image is gone.
    super::fs::release_exec_read(pid);
    {
        let mut tables = super::fd::FD_TABLES.lock();
        if let Some(table) = tables.get_mut(&pid) {
            let doomed: Vec<i32> = table.cloexec.iter().copied().collect();
            for fd in doomed {
                if let Ok(desc) = table.close(fd) {
                    if let Some(id) = desc.socket_id() {
                        crate::drivers::network::close_socket(id);
                    }
                }
            }
        }
    }
    // Credentials are preserved; capabilities are re-derived for the NEW binary
    // (server-authority caps of the old one are not inheritable, the new path's
    // per-binary grant applies).
    crate::kernel::security::SECURITY.write().register_inherited(pid, pid, &path);
    set_block(pid, block);
    EXEC_RESUME.lock().insert(pid, (image.entry, image.stack_pointer));
    EXEC_PENDING.fetch_add(1, Ordering::AcqRel);
    crate::serial_println!("[syscall] execve: pid={} replaced its image with {}", pid, path);
    Ok(0)
}
