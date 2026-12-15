//! Shared MikroOS Ring-3 syscall wrappers (`libmikro`).
//!
//! ABI (x86_64): `rax` = syscall number; args in `rdi, rsi, rdx, r10, r8, r9`;
//! the return value (negative = error) comes back in `rax` via `int 0x80`.
//!
//! ABI (aarch64): `svc #0`, number in `x8`, args in `x0..x5` (same order),
//! return value in `x0`; the kernel preserves every other register.
//!
//! This crate owns the raw `syscall0..5` stubs and the safe wrappers that are
//! byte-for-byte identical between `userland/` and `gui/`. Each consumer
//! re-exports everything here (`pub use libmikro::*`) and adds its own
//! crate-specific wrappers (networking record shapes, GUI framebuffer/input/
//! terminal calls) on top of the re-exported raw `syscall3`/`syscall5`.
#![no_std]

use core::arch::asm;

#[cfg(not(any(target_arch = "x86_64", target_arch = "aarch64")))]
compile_error!("libmikro: unsupported target architecture");

pub use mikro_abi::*;

// ── Raw syscall stubs ─────────────────────────────────────────────────────────
//
// `pub` so dependent crates can build their own wrappers for the syscalls that
// don't have a shared shape (e.g. GUI `fb_*`, networking records).

#[cfg(target_arch = "x86_64")]
#[inline(always)]
pub unsafe fn syscall3(num: u64, a0: u64, a1: u64, a2: u64) -> i64 {
    let ret: i64;
    asm!(
        // Fast system call (R1-M6). Kernel keeps int 0x80 too, so this is a drop-in:
        // number in rax, args in rdi/rsi/rdx, result in rax. CPU clobbers rcx/r11.
        "syscall",
        in("rax") num,
        in("rdi") a0,
        in("rsi") a1,
        in("rdx") a2,
        lateout("rax") ret,
        out("rcx") _,
        out("r11") _,
        clobber_abi("C"),
    );
    ret
}

#[cfg(target_arch = "x86_64")]
#[inline(always)]
pub unsafe fn syscall5(num: u64, a0: u64, a1: u64, a2: u64, a3: u64, a4: u64) -> i64 {
    let ret: i64;
    asm!(
        "syscall",
        in("rax") num,
        in("rdi") a0,
        in("rsi") a1,
        in("rdx") a2,
        in("r10") a3,
        in("r8") a4,
        lateout("rax") ret,
        out("rcx") _,
        out("r11") _,
        clobber_abi("C"),
    );
    ret
}

#[cfg(target_arch = "x86_64")]
#[inline(always)]
pub unsafe fn syscall6(num: u64, a0: u64, a1: u64, a2: u64, a3: u64, a4: u64, a5: u64) -> i64 {
    let ret: i64;
    asm!(
        "syscall",
        in("rax") num,
        in("rdi") a0,
        in("rsi") a1,
        in("rdx") a2,
        in("r10") a3,
        in("r8") a4,
        in("r9") a5,
        lateout("rax") ret,
        out("rcx") _,
        out("r11") _,
        clobber_abi("C"),
    );
    ret
}

// aarch64: `svc #0`, number in x8, args in x0..x5, result in x0. The kernel
// preserves all other registers (Linux-style), so only x0 is an output.
// `svc` may read/write memory through the argument pointers, so no
// `nomem`/`readonly`; it does not touch the user stack.
#[cfg(target_arch = "aarch64")]
#[inline(always)]
pub unsafe fn syscall3(num: u64, a0: u64, a1: u64, a2: u64) -> i64 {
    let ret: i64;
    asm!(
        "svc #0",
        in("x8") num,
        inlateout("x0") a0 => ret,
        in("x1") a1,
        in("x2") a2,
        options(nostack),
    );
    ret
}

#[cfg(target_arch = "aarch64")]
#[inline(always)]
pub unsafe fn syscall5(num: u64, a0: u64, a1: u64, a2: u64, a3: u64, a4: u64) -> i64 {
    let ret: i64;
    asm!(
        "svc #0",
        in("x8") num,
        inlateout("x0") a0 => ret,
        in("x1") a1,
        in("x2") a2,
        in("x3") a3,
        in("x4") a4,
        options(nostack),
    );
    ret
}

#[cfg(target_arch = "aarch64")]
#[inline(always)]
pub unsafe fn syscall6(num: u64, a0: u64, a1: u64, a2: u64, a3: u64, a4: u64, a5: u64) -> i64 {
    let ret: i64;
    asm!(
        "svc #0",
        in("x8") num,
        inlateout("x0") a0 => ret,
        in("x1") a1,
        in("x2") a2,
        in("x3") a3,
        in("x4") a4,
        in("x5") a5,
        options(nostack),
    );
    ret
}

// ── Process ──────────────────────────────────────────────────────────────────

/// Terminate the calling process. Never returns (spins yielding as a safety net).
pub fn exit(code: i32) -> ! {
    unsafe {
        syscall3(SYS_EXIT, code as u64, 0, 0);
    }
    loop {
        unsafe { syscall3(SYS_YIELD, 0, 0, 0) };
    }
}

/// Yield the CPU to the next scheduled process.
pub fn r#yield() {
    unsafe {
        syscall3(SYS_YIELD, 0, 0, 0);
    }
}

/// Sleep for `ticks` timer ticks.
pub fn sleep(ticks: u64) {
    unsafe {
        syscall3(SYS_SLEEP, ticks, 0, 0);
    }
}

pub fn getpid() -> i64 {
    unsafe { syscall3(SYS_GETPID, 0, 0, 0) }
}

/// Duplicate the calling process (R5). Returns the child pid in the parent, 0 in
/// the child, and a negative errno on failure. The child is a copy of the parent
/// (memory, registers, identity, open files, cwd) and resumes right after this call.
pub fn fork() -> i64 {
    unsafe { syscall3(SYS_FORK, 0, 0, 0) }
}

pub fn getuid() -> u32 {
    (unsafe { syscall3(SYS_GETUID, 0, 0, 0) }) as u32
}

pub fn getgid() -> u32 {
    (unsafe { syscall3(SYS_GETGID, 0, 0, 0) }) as u32
}

/// Send `signal` to process `target_pid`. `SIGKILL` terminates it at once;
/// `SIGTERM`/`SIGINT`/`SIGHUP` set a pending bit the target reads with
/// [`sig_pending`] (it is killed if it doesn't within 5 s); 0 only checks.
/// Returns 0 on success, negative on error (no such process / permission
/// denied / EINVAL for an unsupported signal). See [`kill_group`].
pub fn kill(target_pid: u64, signal: i32) -> i64 {
    unsafe { syscall3(SYS_KILL, target_pid, signal as u64, 0) }
}

/// Send `signal` to every member of process group `pgid` (`kill(-pgid, sig)`).
pub fn kill_group(pgid: u64, signal: i32) -> i64 {
    unsafe { syscall3(SYS_KILL, (pgid as i64).wrapping_neg() as u64, signal as u64, 0) }
}

/// Block until child `pid` (or any child, for [`WAIT_ANY`]) terminates and reap
/// it. Returns `Ok((child_pid, exit_code))`, or `Err(errno)` — `-10` (ECHILD)
/// when there is no such child.
pub fn wait(pid: u64) -> Result<(u64, i32), i64> {
    let r = unsafe { syscall3(SYS_WAIT, pid, 0, 0) };
    if r < 0 {
        Err(r)
    } else {
        Ok(((r as u64) >> 32, r as u32 as i32))
    }
}

/// Read-and-clear the caller's pending soft-signal mask (bit n = signal n, e.g.
/// `1 << SIGTERM`). Calling it acknowledges the signals and cancels the kill
/// escalation, so a process that handles SIGTERM should poll this and exit.
pub fn sig_pending() -> u64 {
    (unsafe { syscall3(SYS_SIG_PENDING, 0, 0, 0) }) as u64
}

/// Move process `pid` (0 = self) into process group `pgid` (0 = its own pid).
/// Returns 0 or a negative errno.
pub fn setpgid(pid: u64, pgid: u64) -> i64 {
    unsafe { syscall3(SYS_SETPGID, pid, pgid, 0) }
}

/// Process-group id of `pid` (0 = self), or a negative errno.
pub fn getpgid(pid: u64) -> i64 {
    unsafe { syscall3(SYS_SETPGID, pid, SETPGID_QUERY, 0) }
}

/// Read process-table entry `index` into `out`. Returns 1 if filled, 0 past the
/// end, negative on error. Indices are into the *caller-visible* list (RBAC may
/// hide other users' processes), so iterate from 0 until it returns 0.
pub fn procinfo(index: u64, out: &mut ProcInfo) -> i64 {
    unsafe { syscall3(SYS_PROCINFO, index, out as *mut ProcInfo as u64, 0) }
}

/// Fill `out` with the current login session (uid/gid/role/username). Returns 0
/// on success; `out.has_session` is 0 when no interactive login has happened.
pub fn session_info(out: &mut SessionInfo) -> i64 {
    unsafe { syscall3(SYS_SESSION_INFO, out as *mut SessionInfo as u64, 0, 0) }
}

/// Fill `out` with kernel/OS identification (sysname/release/version/machine).
pub fn uname(out: &mut SysUname) -> i64 {
    unsafe { syscall3(SYS_UNAME, out as *mut SysUname as u64, 0, 0) }
}

/// Fill `out` with a system resource snapshot (uptime, heap, frames, processes).
pub fn sysinfo(out: &mut SysInfo) -> i64 {
    unsafe { syscall3(SYS_SYSINFO, out as *mut SysInfo as u64, 0, 0) }
}

// ── Memory management ────────────────────────────────────────────────────────

// (`mmap_anon` / `munmap` for anonymous memory are defined with the thread
// helpers further down.)

/// Map `len` bytes of open file `fd` from page-aligned `offset`. `flags` is
/// `MAP_SHARED` or `MAP_PRIVATE`. Returns the base address or a negative errno.
pub fn mmap_file(len: u64, prot: u64, flags: u64, fd: i64, offset: u64) -> i64 {
    unsafe { syscall6(SYS_MMAP, 0, len, prot, flags, fd as u64, offset) }
}

pub fn mprotect(addr: u64, len: u64, prot: u64) -> i64 {
    unsafe { syscall3(SYS_MPROTECT, addr, len, prot) }
}

/// Write back the MAP_SHARED file pages of `[addr, addr+len)`.
pub fn msync(addr: u64, len: u64, flags: u64) -> i64 {
    unsafe { syscall3(SYS_MSYNC, addr, len, flags) }
}

/// `MADV_DONTNEED` / `MADV_PAGEOUT` / … on `[addr, addr+len)`.
pub fn madvise(addr: u64, len: u64, advice: u64) -> i64 {
    unsafe { syscall3(SYS_MADVISE, addr, len, advice) }
}

/// Set the caller's `RLIMIT_RSS` / `RLIMIT_AS` (bytes; `RLIM_INFINITY` = none).
pub fn setrlimit(resource: u64, value: u64) -> i64 {
    unsafe { syscall3(SYS_SETRLIMIT, resource, value, 0) }
}

/// Read the caller's limit for `resource`.
pub fn getrlimit(resource: u64) -> Result<u64, i64> {
    let mut v: u64 = 0;
    let r = unsafe { syscall3(SYS_GETRLIMIT, resource, &mut v as *mut u64 as u64, 0) };
    if r < 0 { Err(r) } else { Ok(v) }
}

/// Fill `out` with system memory statistics (total RAM, free, page cache, zram).
pub fn meminfo(out: &mut MemInfo) -> i64 {
    unsafe { syscall3(SYS_MEMINFO, out as *mut MemInfo as u64, 0, 0) }
}

/// Fill `out` with `pid`'s memory statistics (0 = self).
pub fn proc_meminfo(pid: u64, out: &mut ProcMemInfo) -> i64 {
    unsafe { syscall3(SYS_PROC_MEMINFO, pid, out as *mut ProcMemInfo as u64, 0) }
}

/// Create symbolic link `link` pointing at `target`. Returns 0 on success.
pub fn symlink(target: &[u8], link: &[u8]) -> i64 {
    unsafe {
        syscall5(
            SYS_SYMLINK,
            target.as_ptr() as u64, target.len() as u64,
            link.as_ptr() as u64, link.len() as u64,
            0,
        )
    }
}

/// Read the target of symlink `path` into `buf`. Returns the byte length written,
/// or negative on error. `path` is NUL-terminated.
pub fn readlink(path: &[u8], buf: &mut [u8]) -> i64 {
    unsafe { syscall3(SYS_READLINK, path.as_ptr() as u64, buf.as_mut_ptr() as u64, buf.len() as u64) }
}

/// Wall-clock time: seconds since the Unix epoch (from the real CMOS RTC).
pub fn gettime() -> i64 {
    unsafe { syscall3(SYS_GET_TIME, 0, 0, 0) }
}

// ── File I/O ───────────────────────────────────────────────────────────────────

/// Open a NUL-terminated path. Returns an fd (>= 0) or a negative errno.
pub fn open(path: &[u8], flags: i32, mode: u32) -> i64 {
    unsafe { syscall3(SYS_OPEN, path.as_ptr() as u64, flags as u64, mode as u64) }
}

pub fn close(fd: i64) -> i64 {
    unsafe { syscall3(SYS_CLOSE, fd as u64, 0, 0) }
}

/// Read up to `buf.len()` bytes into `buf`. Returns count, 0 at EOF, or a
/// negative error (e.g. EAGAIN for stdin when nothing is buffered yet).
pub fn read(fd: i64, buf: &mut [u8]) -> i64 {
    unsafe { syscall3(SYS_READ, fd as u64, buf.as_mut_ptr() as u64, buf.len() as u64) }
}

/// Write all bytes in `buf`, looping over partial writes.
pub fn write(fd: i64, buf: &[u8]) -> i64 {
    let mut written = 0usize;
    while written < buf.len() {
        let n = unsafe {
            syscall3(
                SYS_WRITE,
                fd as u64,
                buf[written..].as_ptr() as u64,
                (buf.len() - written) as u64,
            )
        };
        if n <= 0 {
            return if written > 0 { written as i64 } else { n };
        }
        written += n as usize;
    }
    written as i64
}

/// Create a pipe: `fds` receives `[read_fd, write_fd]`. Returns 0 or a negative
/// errno. Reads block while the pipe is empty and return 0 once every write end
/// is closed; writes block while it is full.
pub fn pipe(fds: &mut [i32; 2]) -> i64 {
    unsafe { syscall3(SYS_PIPE_NEW, fds.as_mut_ptr() as u64, 0, 0) }
}

/// Make `new` refer to the same open file / pipe end as `old`. Returns `new` or
/// a negative errno. Redirecting 0/1/2 overrides the console stdio.
pub fn dup2(old: i64, new: i64) -> i64 {
    unsafe { syscall3(SYS_DUP2, old as u64, new as u64, 0) }
}

/// Launch a captured terminal child from a NUL-separated `argv` (argv[0] = the
/// program) with stdin/stdout/stderr taken from this process's fds `stdio`
/// (-1 = the default terminal capture). Returns the child pid or a negative
/// errno (ENOEXEC if the program is not an ELF).
pub fn term_spawn_ex(argv: &[u8], stdio: &[i32; 3]) -> i64 {
    unsafe {
        syscall3(
            SYS_TERM_SPAWN_EX,
            argv.as_ptr() as u64,
            argv.len() as u64,
            stdio.as_ptr() as u64,
        )
    }
}

/// Reposition the file offset. `whence`: 0=SET, 1=CUR, 2=END.
pub fn seek(fd: i64, offset: i64, whence: i32) -> i64 {
    unsafe { syscall3(SYS_SEEK, fd as u64, offset as u64, whence as u64) }
}

/// Stat a NUL-terminated path. Returns 0 on success.
pub fn stat(path: &[u8], out: &mut Stat) -> i64 {
    unsafe { syscall3(SYS_STAT, path.as_ptr() as u64, out as *mut Stat as u64, 0) }
}

/// Stat an open descriptor. Returns 0 on success.
pub fn fstat(fd: i64, out: &mut Stat) -> i64 {
    unsafe { syscall3(SYS_FSTAT, fd as u64, out as *mut Stat as u64, 0) }
}

pub fn mkdir(path: &[u8], mode: u32) -> i64 {
    unsafe { syscall3(SYS_MKDIR, path.as_ptr() as u64, mode as u64, 0) }
}

pub fn rmdir(path: &[u8]) -> i64 {
    unsafe { syscall3(SYS_RMDIR, path.as_ptr() as u64, 0, 0) }
}

pub fn unlink(path: &[u8]) -> i64 {
    unsafe { syscall3(SYS_UNLINK, path.as_ptr() as u64, 0, 0) }
}

/// Read one directory entry by index. Returns 1 if `out` was filled, 0 at the
/// end of the directory, or a negative error.
pub fn readdir(path: &[u8], index: u64, out: &mut DirEntry) -> i64 {
    unsafe { syscall3(SYS_READDIR, path.as_ptr() as u64, index, out as *mut DirEntry as u64) }
}

pub fn chdir(path: &[u8]) -> i64 {
    unsafe { syscall3(SYS_CHDIR, path.as_ptr() as u64, 0, 0) }
}

/// Fill `buf` with the NUL-terminated cwd; returns the length (excluding NUL).
pub fn getcwd(buf: &mut [u8]) -> i64 {
    unsafe { syscall3(SYS_GETCWD, buf.as_mut_ptr() as u64, buf.len() as u64, 0) }
}

pub fn chmod(path: &[u8], mode: u32) -> i64 {
    unsafe { syscall3(SYS_CHMOD, path.as_ptr() as u64, mode as u64, 0) }
}

pub fn chown(path: &[u8], uid: u32, gid: u32) -> i64 {
    unsafe { syscall3(SYS_CHOWN, path.as_ptr() as u64, uid as u64, gid as u64) }
}

pub fn rename(old: &[u8], new: &[u8]) -> i64 {
    unsafe { syscall3(SYS_RENAME, old.as_ptr() as u64, new.as_ptr() as u64, 0) }
}

/// Flush a file descriptor to durable storage. Returns 0 on success.
pub fn fsync(fd: i64) -> i64 {
    unsafe { syscall3(SYS_FSYNC, fd as u64, 0, 0) }
}

// ── IPC ────────────────────────────────────────────────────────────────────────

/// Send `buf` to process `dest`'s mailbox. Returns bytes sent, or a negative
/// errno (-11 = receiver mailbox full).
pub fn msgsend(dest: u64, buf: &[u8]) -> i64 {
    unsafe { syscall3(SYS_MSGSEND, dest, buf.as_ptr() as u64, buf.len() as u64) }
}

/// Synchronous call: send `req` to `dest` (a pid, or an endpoint handle OR'd with
/// [`MSG_CALL_HANDLE`]) and block until its reply lands in `reply` or
/// `timeout_ticks` pass (0 = wait forever). Returns the reply's FULL length
/// (greater than `reply.len()` ⇒ truncated), or a negative errno: -110
/// (ETIMEDOUT), -104 (ECONNRESET: callee died), -36 (EMSGSIZE).
pub fn msg_call(dest: u64, req: &[u8], reply: &mut [u8], timeout_ticks: u64) -> i64 {
    unsafe {
        syscall6(
            SYS_MSG_CALL,
            dest,
            req.as_ptr() as u64,
            req.len() as u64,
            reply.as_mut_ptr() as u64,
            reply.len() as u64,
            timeout_ticks,
        )
    }
}

/// If `msg` (as received by msgrecv) is a `msg_call` request, split it into
/// `(call_id, request payload)`; reply with [`msg_reply`] using the sender pid.
pub fn parse_call(msg: &[u8]) -> Option<(u64, &[u8])> {
    if msg.len() < MSG_CALL_HDR_LEN {
        return None;
    }
    let magic = u64::from_le_bytes(msg[0..8].try_into().ok()?);
    if magic != MSG_CALL_MAGIC {
        return None;
    }
    let id = u64::from_le_bytes(msg[8..16].try_into().ok()?);
    Some((id, &msg[MSG_CALL_HDR_LEN..]))
}

/// Answer call `call_id` from `caller_pid` with `reply`. Returns bytes posted or
/// a negative errno (-2 ENOENT: no such outstanding call, e.g. it timed out).
pub fn msg_reply(caller_pid: u64, call_id: u64, reply: &[u8]) -> i64 {
    unsafe {
        syscall5(SYS_MSG_REPLY, caller_pid, call_id, reply.as_ptr() as u64, reply.len() as u64, 0)
    }
}

// ── Memory ──────────────────────────────────────────────────────────────────────

/// Eagerly commit (map+zero) the demand-zero pages backing `[ptr, ptr+len)` in a
/// single syscall, so a large freshly-allocated buffer doesn't pay one page-fault
/// trap per page on first write. Returns the number of pages committed.
pub fn mem_commit(ptr: *const u8, len: usize) -> i64 {
    unsafe { syscall3(SYS_MEM_COMMIT, ptr as u64, len as u64, 0) }
}

// ── Block device (R2: raw disk I/O for the user-space FS server) ──────────────

/// Number of 512-byte sectors on the primary disk (0 if absent). Requires the
/// `HW_BLOCK` capability (granted only to the filesystem server).
pub fn blk_info() -> i64 {
    unsafe { syscall3(SYS_BLK_INFO, 0, 0, 0) }
}

/// Read `count` 512-byte sectors starting at `lba` into `buf` (must be
/// `count*512` bytes). Returns sectors read or a negative errno.
pub fn blk_read(lba: u64, count: u64, buf: &mut [u8]) -> i64 {
    if buf.len() < (count as usize) * 512 {
        return -22; // EINVAL
    }
    unsafe { syscall3(SYS_BLK_READ, lba, count, buf.as_mut_ptr() as u64) }
}

/// Write `count` 512-byte sectors starting at `lba` from `buf`. Returns sectors
/// written or a negative errno.
pub fn blk_write(lba: u64, count: u64, buf: &[u8]) -> i64 {
    if buf.len() < (count as usize) * 512 {
        return -22; // EINVAL
    }
    unsafe { syscall3(SYS_BLK_WRITE, lba, count, buf.as_ptr() as u64) }
}

/// Publish this process under the service `name` (R3-P0). Returns 0, or a negative
/// errno (EEXIST if a live process already holds the name).
pub fn svc_register(name: &str) -> i64 {
    unsafe { syscall3(SYS_SVC_REGISTER, name.as_ptr() as u64, name.len() as u64, 0) }
}

/// Resolve a service `name` to its owning pid (R3-P0), or a negative errno (ENOENT).
pub fn svc_lookup(name: &str) -> i64 {
    unsafe { syscall3(SYS_SVC_LOOKUP, name.as_ptr() as u64, name.len() as u64, 0) }
}

// ── Global clipboard: session-wide copy/paste buffer + history ────────────────
/// Replace the current clip with `bytes` (truncated to the kernel cap). Returns
/// the number of bytes stored.
pub fn clip_set(bytes: &[u8]) -> i64 {
    unsafe { syscall3(SYS_CLIP_SET, bytes.as_ptr() as u64, bytes.len() as u64, 0) }
}

/// Copy the current clip into `out`; returns the clip's full length (which may
/// exceed `out.len()` if it was truncated). Pass an empty slice to size-probe.
pub fn clip_get(out: &mut [u8]) -> i64 {
    unsafe { syscall3(SYS_CLIP_GET, out.as_mut_ptr() as u64, out.len() as u64, 0) }
}

/// Number of clipboard-history entries (previous clips).
pub fn clip_hist_count() -> i64 {
    unsafe { syscall3(SYS_CLIP_HIST, 0, 0, 0) }
}

/// Copy history entry `idx` (0 = most recent) into `out`; returns the entry's
/// full length, or -1 if `idx` is out of range.
pub fn clip_hist_get(idx: usize, out: &mut [u8]) -> i64 {
    unsafe { syscall3(SYS_CLIP_HIST, idx as u64, out.as_mut_ptr() as u64, out.len() as u64) }
}

// ── R8 vDSO fast path: read tick/uptime/clock with no ring transition ─────────
/// Process-cached vDSO pointer: 0 = not yet probed, 1 = absent, else the page VA.
static VDSO_PTR: core::sync::atomic::AtomicU64 = core::sync::atomic::AtomicU64::new(0);
const VDSO_MAGIC: u64 = 0x6D696B_726F5644;

#[repr(C)]
struct VdsoData {
    magic: u64,
    version: u32,
    timer_hz: u32,
    tick: u64,
    uptime_ms: u64,
    unix_secs: u64,
}

fn vdso() -> Option<*const VdsoData> {
    use core::sync::atomic::Ordering;
    let p = VDSO_PTR.load(Ordering::Relaxed);
    if p == 1 {
        return None;
    }
    if p != 0 {
        return Some(p as *const VdsoData);
    }
    // Probe once: the kernel confirms the page is mapped+readable before returning it.
    let base = unsafe { syscall3(SYS_VDSO_BASE, 0, 0, 0) };
    if base > 0 {
        let d = base as *const VdsoData;
        if unsafe { core::ptr::read_volatile(&(*d).magic) } == VDSO_MAGIC {
            VDSO_PTR.store(base as u64, Ordering::Relaxed);
            return Some(d);
        }
    }
    VDSO_PTR.store(1, Ordering::Relaxed);
    None
}

/// True if the vDSO fast path is available (page mapped + valid).
pub fn vdso_available() -> bool {
    vdso().is_some()
}

/// Monotonic timer tick via the vDSO (no syscall), or -1 if unavailable.
pub fn vdso_tick() -> i64 {
    match vdso() {
        Some(d) => (unsafe { core::ptr::read_volatile(&(*d).tick) }) as i64,
        None => -1,
    }
}

/// Milliseconds since boot via the vDSO (no syscall), or -1 if unavailable.
pub fn vdso_uptime_ms() -> i64 {
    match vdso() {
        Some(d) => (unsafe { core::ptr::read_volatile(&(*d).uptime_ms) }) as i64,
        None => -1,
    }
}

/// Wall-clock seconds since the Unix epoch via the vDSO (no syscall), or -1.
pub fn vdso_unix_secs() -> i64 {
    match vdso() {
        Some(d) => (unsafe { core::ptr::read_volatile(&(*d).unix_secs) }) as i64,
        None => -1,
    }
}

/// Resolve `name` to an unforgeable **endpoint handle** in this process's handle
/// table (R3-P1). Holding the handle authorizes IPC to the service.
pub fn svc_lookup_h(name: &str) -> i64 {
    unsafe { syscall3(SYS_SVC_LOOKUP_H, name.as_ptr() as u64, name.len() as u64, 0) }
}

/// Send a mailbox message to the endpoint `handle` references (R3-P1 send-to-handle).
pub fn msg_send_h(handle: i64, buf: &[u8]) -> i64 {
    unsafe { syscall3(SYS_MSG_SEND_H, handle as u64, buf.as_ptr() as u64, buf.len() as u64) }
}

/// Transfer `obj_handle` to the process behind `dest_handle` (R3-P1); returns the new
/// handle id in the target's table.
pub fn handle_grant(dest_handle: i64, obj_handle: i64) -> i64 {
    unsafe { syscall3(SYS_HANDLE_GRANT, dest_handle as u64, obj_handle as u64, 0) }
}

/// Derive a `ShmSeg` handle for a segment this process owns (R3-P1).
pub fn handle_for_shm(shm_id: u64) -> i64 {
    unsafe { syscall3(SYS_HANDLE_FOR_SHM, shm_id, 0, 0) }
}

/// Close a handle.
pub fn handle_close(handle: i64) -> i64 {
    unsafe { syscall3(SYS_HANDLE_CLOSE, handle as u64, 0, 0) }
}

/// Submit a single-sector async read of `lba` (R6-P14). Returns immediately; the CPU
/// is free until `blk_reap` collects the data. 0 on success, negative errno otherwise.
pub fn blk_submit(lba: u64) -> i64 {
    unsafe { syscall3(SYS_BLK_SUBMIT, lba, 0, 0) }
}

/// Reap an outstanding async read into `buf` (≥512 bytes). Returns 0 = still pending,
/// 1 = done (polled), 2 = done (completion IRQ), or a negative errno.
pub fn blk_reap(buf: &mut [u8]) -> i64 {
    if buf.len() < 512 {
        return -22; // EINVAL
    }
    unsafe { syscall3(SYS_BLK_REAP, buf.as_mut_ptr() as u64, 0, 0) }
}

// ── Filesystem server RPC (R2: the Ring-3 fsd pulls/answers forwarded FS ops) ──

/// Pull the next forwarded FS request into `buf`. Returns its byte length, or 0 if
/// none pending. Requires the `HW_BLOCK` capability (FS server only).
pub fn fs_next_request(buf: &mut [u8]) -> i64 {
    unsafe { syscall3(SYS_FS_NEXT_REQ, buf.as_mut_ptr() as u64, buf.len() as u64, 0) }
}

/// Post the reply (status + data) for the in-flight FS request.
pub fn fs_reply(status: i64, data: &[u8]) -> i64 {
    unsafe { syscall3(SYS_FS_REPLY, status as u64, data.as_ptr() as u64, data.len() as u64) }
}

/// Advisory exclusive lock on a served (fsd) path. `op`: 1 = lock, 0 = unlock.
/// Returns 0 on success, -11 (EAGAIN) if already locked, or a negative errno.
pub fn flock(path: &[u8], op: i32) -> i64 {
    unsafe { syscall3(SYS_FLOCK, path.as_ptr() as u64, op as u64, 0) }
}

/// (FS server) Tell the kernel fsd is mounted and serving, triggering the boot-fs
/// pivot (Data-volume subtrees are routed to fsd). `fresh` = 1 if fsd just formatted
/// (the kernel then seeds the resident contents); 0 on a remount (data already on disk).
pub fn fs_ready(fresh: i32) -> i64 {
    unsafe { syscall3(SYS_FS_READY, fresh as u64, 0, 0) }
}

/// Spawn a new process from the ELF binary at `path` (not NUL-terminated; pass the
/// exact path bytes). Returns the new pid, or a negative errno.
pub fn spawn(path: &[u8]) -> i64 {
    unsafe { syscall3(SYS_SPAWN, path.as_ptr() as u64, path.len() as u64, 0) }
}

// ── Raw NIC frame transport (R2 netd; requires HW_NET) ───────────────────────

/// Write the NIC's MAC (6 bytes) + link-up flag (1 byte) into `out` (>= 7 bytes).
/// Returns 7 on success.
pub fn net_dev_info(out: &mut [u8]) -> i64 {
    unsafe { syscall3(SYS_NET_DEV_INFO, out.as_mut_ptr() as u64, out.len() as u64, 0) }
}

/// Transmit one raw ethernet frame. Returns the byte count sent, or a negative errno.
pub fn net_tx(frame: &[u8]) -> i64 {
    unsafe { syscall3(SYS_NET_TX, frame.as_ptr() as u64, frame.len() as u64, 0) }
}

/// Receive one raw frame into `buf` (non-blocking). Returns its length, 0 if none.
pub fn net_rx(buf: &mut [u8]) -> i64 {
    unsafe { syscall3(SYS_NET_RX, buf.as_mut_ptr() as u64, buf.len() as u64, 0) }
}

// ── User-space port I/O (R6; requires HW_IO_PORT, scoped to PCI config) ───────

/// Read a hardware port (`size` = 1/2/4 bytes). Returns the value or a negative errno.
pub fn io_in(port: u16, size: u8) -> i64 {
    unsafe { syscall3(SYS_IO_IN, port as u64, size as u64, 0) }
}

/// Write a hardware port (`size` = 1/2/4 bytes).
pub fn io_out(port: u16, size: u8, value: u32) -> i64 {
    unsafe { syscall3(SYS_IO_OUT, port as u64, size as u64, value as u64) }
}

/// Grant this process the I/O-port range `[base, base+len)` of a device it serves
/// (R6-P7). `base` must be a real device's I/O base. Returns the granted length.
pub fn io_grant(base: u16, len: u16) -> i64 {
    unsafe { syscall3(SYS_IO_GRANT, base as u64, len as u64, 0) }
}

/// Map a device's MMIO BAR (`phys_base`, a real device BAR) into this address space
/// (R6-P8). Returns the user virtual address of the mapping, or a negative errno.
pub fn mmio_map(phys_base: u64, len: u64) -> i64 {
    unsafe { syscall3(SYS_MMIO_MAP, phys_base, len, 0) }
}

/// Read a 32-bit PCI configuration dword for (bus, dev, func, offset) via the
/// 0xCF8/0xCFC config mechanism. Requires HW_IO_PORT.
pub fn pci_cfg_read(bus: u8, dev: u8, func: u8, off: u8) -> u32 {
    let addr: u32 = 0x8000_0000
        | ((bus as u32) << 16)
        | ((dev as u32) << 11)
        | ((func as u32) << 8)
        | ((off as u32) & 0xFC);
    io_out(0xCF8, 4, addr);
    io_in(0xCFC, 4) as u32
}

// ── IRQ → message (R6; requires HW_INTERRUPT) ────────────────────────────────

/// Subscribe to IRQ line `irq`; returns the current event count (baseline).
pub fn irq_subscribe(irq: u32) -> i64 {
    unsafe { syscall3(SYS_IRQ_SUBSCRIBE, irq as u64, 0, 0) }
}

/// Block until IRQ `irq`'s event count exceeds `last`, then return the new count.
/// The kernel sleeps the caller until the IRQ fires (no busy-polling).
pub fn irq_wait(irq: u32, last: u64) -> i64 {
    unsafe { syscall3(SYS_IRQ_WAIT, irq as u64, last, 0) }
}

/// Declare this process the sole NIC RX drainer (R6 netd cutover). After this the
/// kernel stops draining the ring and consumes frames via `net_inject`.
pub fn net_own_rx() -> i64 {
    unsafe { syscall3(SYS_NET_OWN_RX, 0, 0, 0) }
}

/// Hand a drained frame back to the in-kernel network stack (netd as RX owner).
pub fn net_inject(frame: &[u8]) -> i64 {
    unsafe { syscall3(SYS_NET_INJECT, frame.as_ptr() as u64, frame.len() as u64, 0) }
}

// ── Randomness, routing, packet filter, NTP ──────────────────────────────────

/// Fill `buf` from the kernel CSPRNG (ChaCha20 DRBG). Returns the byte count
/// (at most 64 KiB per call) or a negative errno. Loop for larger buffers.
pub fn getrandom(buf: &mut [u8]) -> i64 {
    unsafe { syscall3(SYS_GETRANDOM, buf.as_mut_ptr() as u64, buf.len() as u64, 0) }
}

/// Fill all of `buf` with secure random bytes. Returns false on failure.
pub fn getrandom_fill(buf: &mut [u8]) -> bool {
    let mut off = 0;
    while off < buf.len() {
        let n = getrandom(&mut buf[off..]);
        if n <= 0 {
            return false;
        }
        off += n as usize;
    }
    true
}

/// Add a route (requires NET_ADMIN). `route.gateway` = 0 means on-link; an empty
/// `iface` means eth0; flags are derived by the kernel. Returns 1 or a negative
/// errno (-17 EEXIST, -6 ENXIO bad iface, -101 gateway not on-link, -22 EINVAL).
pub fn net_route_add(route: &NetRoute) -> i64 {
    unsafe { syscall3(SYS_NET_IFCTL, 5, route as *const NetRoute as u64, 0) }
}

/// Delete the route with exactly `route.destination` + `route.netmask`
/// (requires NET_ADMIN). Returns 1 or a negative errno (-2 ENOENT).
pub fn net_route_del(route: &NetRoute) -> i64 {
    unsafe { syscall3(SYS_NET_IFCTL, 6, route as *const NetRoute as u64, 0) }
}

/// One inbound packet-filter rule (see `fw_add`).
#[derive(Debug, Clone, Copy, Default)]
pub struct FwRule {
    /// true = drop, false = accept.
    pub drop: bool,
    /// 0 = any, 1 = ICMP, 6 = TCP, 17 = UDP.
    pub proto: u8,
    /// Destination port range (inclusive); 0..0 = any. TCP/UDP only.
    pub port_lo: u16,
    pub port_hi: u16,
    pub src: [u8; 4],
    /// Source prefix length (0 = any source).
    pub src_prefix: u8,
    /// Packets matched (filled by `fw_list`).
    pub hits: u64,
}

fn fw_pack(r: &FwRule) -> (u64, u64) {
    let spec = (r.port_hi as u64) | ((r.port_lo as u64) << 16) | ((r.proto as u64) << 32) | ((r.drop as u64) << 40);
    let src = ipv4_pack(r.src) | ((r.src_prefix as u64) << 32);
    (spec, src)
}

/// Append a rule (first match wins; no match = accept). `insert_at` = Some(i)
/// inserts before rule i instead. Requires NET_ADMIN. Returns 1 or a negative errno.
pub fn fw_add(rule: &FwRule, insert_at: Option<u8>) -> i64 {
    let (mut spec, src) = fw_pack(rule);
    if let Some(i) = insert_at {
        spec |= ((i as u64).saturating_add(1).min(255)) << 48;
    }
    unsafe { syscall3(SYS_NET_FIREWALL, 0, spec, src) }
}

/// Read the rule list into `out`. Returns the number of rules written (or negative).
pub fn fw_list(out: &mut [FwRule]) -> i64 {
    let mut raw = [[0u64; 3]; 64];
    let max = out.len().min(raw.len());
    let n = unsafe { syscall3(SYS_NET_FIREWALL, 1, raw.as_mut_ptr() as u64, max as u64) };
    if n < 0 {
        return n;
    }
    for (o, r) in out.iter_mut().zip(raw.iter()).take(n as usize) {
        let (spec, src, hits) = (r[0], r[1], r[2]);
        *o = FwRule {
            drop: spec & (1 << 40) != 0,
            proto: (spec >> 32) as u8,
            port_lo: (spec >> 16) as u16,
            port_hi: spec as u16,
            src: ipv4_unpack(src & 0xffff_ffff),
            src_prefix: (src >> 32) as u8,
            hits,
        };
    }
    n
}

/// Remove all rules (default-allow). Requires NET_ADMIN.
pub fn fw_flush() -> i64 {
    unsafe { syscall3(SYS_NET_FIREWALL, 2, 0, 0) }
}

/// Delete rule `index`. Requires NET_ADMIN. Returns 1 or -2 (ENOENT).
pub fn fw_del(index: u64) -> i64 {
    unsafe { syscall3(SYS_NET_FIREWALL, 3, index, 0) }
}

/// Total packets dropped by the filter since boot.
pub fn fw_drops() -> i64 {
    unsafe { syscall3(SYS_NET_FIREWALL, 4, 0, 0) }
}

/// SNTP: ask `server` (NUL-terminated hostname/dotted quad; None = pool.ntp.org)
/// for the time. `set` = true also sets the system clock (needs SYS_SET_TIME,
/// i.e. an admin session). Returns Unix seconds or a negative errno
/// (-2 unresolvable, -110 timeout, -101 unreachable, -1 not permitted).
pub fn ntp_sync(server: Option<&[u8]>, set: bool) -> i64 {
    let ptr = server.map(|s| s.as_ptr() as u64).unwrap_or(0);
    unsafe { syscall3(SYS_NTP_SYNC, ptr, if set { 0 } else { 1 }, 0) }
}

// ── IPv6-capable sockets & diagnostics (syscalls 278-283) ─────────────────────

/// bind() to an IPv4 or IPv6 `SockAddr` (socket family must match).
pub fn sock_bind_addr(fd: i64, addr: &SockAddr) -> i64 {
    unsafe { syscall3(SYS_SOCK_ADDR, fd as u64, 0, addr as *const SockAddr as u64) }
}

/// connect() to an IPv4 or IPv6 `SockAddr`. TCP blocks for the handshake
/// (-111 refused, -110 timed out, -101 unreachable).
pub fn sock_connect_addr(fd: i64, addr: &SockAddr) -> i64 {
    unsafe { syscall3(SYS_SOCK_ADDR, fd as u64, 1, addr as *const SockAddr as u64) }
}

/// getsockname(): the socket's local address/port.
pub fn sock_name(fd: i64, out: &mut SockAddr) -> i64 {
    unsafe { syscall3(SYS_SOCK_ADDR, fd as u64, 2, out as *mut SockAddr as u64) }
}

/// getpeername(): the connected peer (-107 ENOTCONN if none).
pub fn sock_peer(fd: i64, out: &mut SockAddr) -> i64 {
    unsafe { syscall3(SYS_SOCK_ADDR, fd as u64, 3, out as *mut SockAddr as u64) }
}

/// listen() (backlog 0 = default 8).
pub fn sock_listen(fd: i64, backlog: u64) -> i64 {
    unsafe { syscall3(SYS_LISTEN, fd as u64, backlog, 0) }
}

/// accept(): blocks for the next connection (EAGAIN if non-blocking and none
/// pending). Returns the new fd; `peer` receives the remote address.
pub fn sock_accept(fd: i64, peer: Option<&mut SockAddr>) -> i64 {
    let p = peer.map(|p| p as *mut SockAddr as u64).unwrap_or(0);
    unsafe { syscall3(SYS_ACCEPT, fd as u64, p, 0) }
}

/// Make socket operations non-blocking (-11 EAGAIN instead of waiting).
pub fn sock_set_nonblocking(fd: i64, on: bool) -> i64 {
    unsafe { syscall3(SYS_SOCK_CTL, fd as u64, SOCK_CTL_NONBLOCK, on as u64) }
}

/// Blocking-receive timeout in ms (0 = wait forever; default 5000).
pub fn sock_set_recv_timeout(fd: i64, ms: u64) -> i64 {
    unsafe { syscall3(SYS_SOCK_CTL, fd as u64, SOCK_CTL_RCVTIMEO, ms) }
}

/// shutdown(): `SHUT_RD` / `SHUT_WR` (sends FIN; the peer reads EOF).
pub fn sock_shutdown(fd: i64, how: u64) -> i64 {
    unsafe { syscall3(SYS_SOCK_CTL, fd as u64, SOCK_CTL_SHUTDOWN, how) }
}

/// Readiness without blocking: `SOCK_POLL_*` bits (or a negative errno).
pub fn sock_poll(fd: i64) -> i64 {
    unsafe { syscall3(SYS_SOCK_CTL, fd as u64, SOCK_CTL_POLL, 0) }
}

/// DNS lookup into a `SockAddr`. `family` 0 = IPv6 (AAAA) first, falling back
/// to IPv4 (A); `AF_INET` = A only; `AF_INET6` = AAAA only. `host` must be
/// NUL-terminated. Returns the family found or a negative errno.
pub fn resolve_addr(host: &[u8], family: u64, out: &mut SockAddr) -> i64 {
    unsafe { syscall3(SYS_NET_RESOLVE_ADDR, host.as_ptr() as u64, out as *mut SockAddr as u64, family) }
}

/// One ICMPv6 echo; returns RTT ms, -11 on timeout, -101 if unreachable.
pub fn net_ping6(addr: &[u8; 16], seq: u16, timeout_ms: u64) -> i64 {
    unsafe { syscall3(SYS_NET_PING6, addr.as_ptr() as u64, seq as u64, timeout_ms) }
}

/// Socket table (netstat). Returns the number of records written.
pub fn net_sockets(out: &mut [NetSockInfo]) -> i64 {
    unsafe { syscall3(SYS_NET_SOCKETS, out.as_mut_ptr() as u64, out.len() as u64, 0) }
}

/// IPv6 addresses, default router and RA DNS servers.
pub fn net_addrs6(out: &mut [NetAddr6]) -> i64 {
    unsafe { syscall3(SYS_NET_ADDRS6, out.as_mut_ptr() as u64, out.len() as u64, 0) }
}

// ── sendto/recvfrom, socket options, poll, AF_UNIX, statistics (306-311) ─────

/// sendto() a UDP datagram to `to` (IPv4/IPv6). IPv4 payloads may exceed the
/// MTU (sent as fragments, max 65507). Returns bytes sent or a negative errno
/// (-111 ECONNREFUSED / -113 EHOSTUNREACH report an earlier ICMP error).
pub fn sock_sendto(fd: i64, buf: &[u8], flags: u64, to: &SockAddr) -> i64 {
    unsafe {
        syscall6(
            SYS_SOCK_SENDTO,
            fd as u64,
            buf.as_ptr() as u64,
            buf.len() as u64,
            flags,
            to as *const SockAddr as u64,
            core::mem::size_of::<SockAddr>() as u64,
        )
    }
}

/// sendto() on an AF_UNIX datagram socket.
pub fn sock_sendto_unix(fd: i64, buf: &[u8], flags: u64, to: &SockAddrUn) -> i64 {
    unsafe {
        syscall6(
            SYS_SOCK_SENDTO,
            fd as u64,
            buf.as_ptr() as u64,
            buf.len() as u64,
            flags,
            to as *const SockAddrUn as u64,
            core::mem::size_of::<SockAddrUn>() as u64,
        )
    }
}

/// recvfrom(): one datagram; `from` receives the sender. `flags` =
/// `MSG_PEEK` / `MSG_DONTWAIT`. Returns the length or a negative errno.
pub fn sock_recvfrom(fd: i64, buf: &mut [u8], flags: u64, from: Option<&mut SockAddr>) -> i64 {
    let (p, l) = match from {
        Some(a) => (a as *mut SockAddr as u64, core::mem::size_of::<SockAddr>() as u64),
        None => (0, 0),
    };
    unsafe { syscall6(SYS_SOCK_RECVFROM, fd as u64, buf.as_mut_ptr() as u64, buf.len() as u64, flags, p, l) }
}

/// recvfrom() on an AF_UNIX socket (sender name in `from`, empty if unnamed).
pub fn sock_recvfrom_unix(fd: i64, buf: &mut [u8], flags: u64, from: Option<&mut SockAddrUn>) -> i64 {
    let (p, l) = match from {
        Some(a) => (a as *mut SockAddrUn as u64, core::mem::size_of::<SockAddrUn>() as u64),
        None => (0, 0),
    };
    unsafe { syscall6(SYS_SOCK_RECVFROM, fd as u64, buf.as_mut_ptr() as u64, buf.len() as u64, flags, p, l) }
}

/// getsockopt (integer options; see `SOL_*` / `SO_*` / `TCP_*` / `IP_*`).
/// Returns the value or a negative errno (-92 ENOPROTOOPT).
pub fn sock_getopt(fd: i64, level: u64, name: u64) -> i64 {
    unsafe { syscall5(SYS_SOCK_OPT, fd as u64, 0, level, name, 0) }
}

/// setsockopt (integer options; times in ms). Returns the new value or a
/// negative errno.
pub fn sock_setopt(fd: i64, level: u64, name: u64, value: u64) -> i64 {
    unsafe { syscall5(SYS_SOCK_OPT, fd as u64, 1, level, name, value) }
}

/// poll(): wait up to `timeout_ms` (negative = forever, 0 = check) for one of
/// `fds` to become ready. Returns the number of ready entries (0 = timeout).
pub fn poll(fds: &mut [PollFd], timeout_ms: i64) -> i64 {
    unsafe { syscall3(SYS_POLL, fds.as_mut_ptr() as u64, fds.len() as u64, timeout_ms as u64) }
}

/// select()-style helper over `poll`: `read` / `write` fds; on return the
/// slices keep only the ready descriptors (others set to -1). Returns the
/// number of ready descriptors.
pub fn select(read: &mut [i64], write: &mut [i64], timeout_ms: i64) -> i64 {
    let mut p = [PollFd::default(); 64];
    let mut n = 0;
    for &fd in read.iter() {
        if n < 64 && fd >= 0 {
            p[n] = PollFd { fd: fd as i32, events: POLLIN, revents: 0 };
            n += 1;
        }
    }
    let nr = n;
    for &fd in write.iter() {
        if n < 64 && fd >= 0 {
            p[n] = PollFd { fd: fd as i32, events: POLLOUT, revents: 0 };
            n += 1;
        }
    }
    let r = poll(&mut p[..n], timeout_ms);
    if r < 0 {
        return r;
    }
    let ready_in = |fd: i64, lo: usize, hi: usize, bits: i16| {
        p[lo..hi].iter().any(|e| e.fd as i64 == fd && e.revents & bits != 0)
    };
    let mut count = 0;
    for fd in read.iter_mut() {
        if *fd >= 0 && ready_in(*fd, 0, nr, POLLIN | POLLHUP | POLLERR) {
            count += 1;
        } else {
            *fd = -1;
        }
    }
    for fd in write.iter_mut() {
        if *fd >= 0 && ready_in(*fd, nr, n, POLLOUT | POLLERR) {
            count += 1;
        } else {
            *fd = -1;
        }
    }
    count
}

/// AF_UNIX bind to `path` (abstract kernel namespace).
pub fn unix_bind(fd: i64, path: &[u8]) -> i64 {
    unsafe { syscall5(SYS_SOCK_UNIX, fd as u64, 0, path.as_ptr() as u64, path.len() as u64, 0) }
}

/// AF_UNIX connect to `path` (-111 ECONNREFUSED if nothing listens there).
pub fn unix_connect(fd: i64, path: &[u8]) -> i64 {
    unsafe { syscall5(SYS_SOCK_UNIX, fd as u64, 1, path.as_ptr() as u64, path.len() as u64, 0) }
}

/// AF_UNIX getsockname / getpeername.
pub fn unix_name(fd: i64, peer: bool, out: &mut SockAddrUn) -> i64 {
    unsafe { syscall5(SYS_SOCK_UNIX, fd as u64, if peer { 3 } else { 2 }, out as *mut SockAddrUn as u64, 0, 0) }
}

/// socketpair(AF_UNIX, `sock_type`): two connected fds.
pub fn unix_socketpair(sock_type: u64, fds: &mut [i32; 2]) -> i64 {
    unsafe { syscall5(SYS_SOCK_UNIX, 0, 4, fds.as_mut_ptr() as u64, sock_type, 0) }
}

/// Protocol counters (`NET_STAT_NAMES` order). Returns how many were written.
pub fn net_proto_stats(out: &mut [u64]) -> i64 {
    unsafe { syscall3(SYS_NET_STATS, 0, out.as_mut_ptr() as u64, out.len() as u64) }
}

/// Per-socket traffic counters.
pub fn net_sock_stats(out: &mut [NetSockStats]) -> i64 {
    unsafe { syscall3(SYS_NET_STATS, 1, out.as_mut_ptr() as u64, out.len() as u64) }
}

/// eth0's IPv4 configuration (`net_ifctl` op 3; NET_ADMIN).
pub fn net_get_config(out: &mut NetConfig) -> i64 {
    unsafe { syscall3(SYS_NET_IFCTL, 3, out as *mut NetConfig as u64, 0) }
}

/// Static IPv4 configuration for eth0 (op 4). 1 = applied, 0 = rejected.
pub fn net_set_config(cfg: &NetConfig) -> i64 {
    unsafe { syscall3(SYS_NET_IFCTL, 4, cfg as *const NetConfig as u64, 0) }
}

/// Set only the DNS server (op 7). 1 = applied, 0 = rejected.
pub fn net_set_dns(ip: [u8; 4]) -> i64 {
    unsafe { syscall3(SYS_NET_IFCTL, 7, ipv4_pack(ip), 0) }
}

/// Persist the live eth0 configuration to /etc/system/desktop.conf (op 8;
/// the Settings app's `net_*` keys).
pub fn net_save_config() -> i64 {
    unsafe { syscall3(SYS_NET_IFCTL, 8, 0, 0) }
}

/// Format an IPv6 address (RFC 5952, `::`-compressed) into `buf`; returns
/// the length used (at most 39).
pub fn fmt_ipv6(a: &[u8; 16], buf: &mut [u8; 40]) -> usize {
    let w: [u16; 8] = core::array::from_fn(|i| u16::from_be_bytes([a[2 * i], a[2 * i + 1]]));
    let (mut best, mut best_len, mut i) = (8usize, 0usize, 0usize);
    while i < 8 {
        if w[i] == 0 {
            let st = i;
            while i < 8 && w[i] == 0 {
                i += 1;
            }
            if i - st > best_len && i - st >= 2 {
                best = st;
                best_len = i - st;
            }
        } else {
            i += 1;
        }
    }
    let hex = b"0123456789abcdef";
    let mut n = 0;
    let mut i = 0;
    while i < 8 {
        if i == best {
            buf[n] = b':';
            buf[n + 1] = b':';
            n += 2;
            i += best_len;
            continue;
        }
        if n > 0 && buf[n - 1] != b':' {
            buf[n] = b':';
            n += 1;
        }
        let v = w[i];
        let mut started = false;
        for sh in [12u32, 8, 4, 0] {
            let d = ((v >> sh) & 0xf) as usize;
            if d != 0 || started || sh == 0 {
                buf[n] = hex[d];
                n += 1;
                started = true;
            }
        }
        i += 1;
    }
    n
}

/// Parse an IPv6 address in text form (with `::`; no zone / embedded IPv4).
pub fn parse_ipv6(s: &[u8]) -> Option<[u8; 16]> {
    let s = match s.iter().position(|&c| c == b'%') {
        Some(p) => &s[..p],
        None => s,
    };
    if s.is_empty() || !s.contains(&b':') {
        return None;
    }
    fn groups(part: &[u8], out: &mut [u16; 8]) -> Option<usize> {
        if part.is_empty() {
            return Some(0);
        }
        let mut n = 0;
        for g in part.split(|&c| c == b':') {
            if g.is_empty() || g.len() > 4 || n >= 8 {
                return None;
            }
            let mut v = 0u16;
            for &c in g {
                let d = (c as char).to_digit(16)? as u16;
                v = (v << 4) | d;
            }
            out[n] = v;
            n += 1;
        }
        Some(n)
    }
    let mut words = [0u16; 8];
    let dc = s.windows(2).position(|w| w == b"::");
    match dc {
        Some(p) => {
            let mut h = [0u16; 8];
            let mut t = [0u16; 8];
            let hn = groups(&s[..p], &mut h)?;
            let tn = groups(&s[p + 2..], &mut t)?;
            if hn + tn > 7 {
                return None;
            }
            words[..hn].copy_from_slice(&h[..hn]);
            words[8 - tn..].copy_from_slice(&t[..tn]);
        }
        None => {
            if groups(s, &mut words)? != 8 {
                return None;
            }
        }
    }
    let mut b = [0u8; 16];
    for (i, w) in words.iter().enumerate() {
        b[2 * i..2 * i + 2].copy_from_slice(&w.to_be_bytes());
    }
    Some(b)
}

// ── Debug ───────────────────────────────────────────────────────────────────────

/// Write a line to the kernel serial log (boot diagnostics; visible in graphics
/// mode where stdout/VGA text is not).
pub fn debug(buf: &[u8]) {
    unsafe {
        syscall3(SYS_DEBUG_PRINT, buf.as_ptr() as u64, buf.len() as u64, 0);
    }
}

// ── Threads, futexes, affinity (syscalls 258-265) ─────────────────────────────
//
// Raw wrappers. Higher-level primitives (Mutex, Condvar, Semaphore, RwLock,
// Once, `spawn`) live in [`sync`].

pub mod sync;

/// Start a thread of this process at `entry(arg)` on the stack whose (exclusive)
/// top is `stack_top`. `entry` must never return — finish with [`thread_exit`].
/// Returns the new tid or a negative errno.
pub fn thread_create(entry: extern "C" fn(u64) -> !, stack_top: u64, arg: u64) -> i64 {
    unsafe { syscall3(SYS_THREAD_CREATE, entry as usize as u64, stack_top, arg) }
}

/// End the calling thread. The last thread to exit ends the process.
pub fn thread_exit(code: i32) -> ! {
    unsafe {
        syscall3(SYS_THREAD_EXIT, code as u64, 0, 0);
    }
    loop {
        unsafe { syscall3(SYS_YIELD, 0, 0, 0) };
    }
}

/// Wait for thread `tid` to exit and reap it → its exit code, or a negative errno.
pub fn thread_join(tid: u64) -> Result<i32, i64> {
    let r = unsafe { syscall3(SYS_THREAD_JOIN, tid, 0, 0) };
    if r < 0 { Err(r) } else { Ok(r as u32 as i32) }
}

/// The calling thread's id (the main thread's tid equals the pid).
pub fn gettid() -> u64 {
    unsafe { syscall3(SYS_GETTID, 0, 0, 0) as u64 }
}

/// Set the calling thread's FS base (TLS pointer).
pub fn thread_set_fs_base(addr: u64) -> i64 {
    unsafe { syscall3(SYS_THREAD_SET_FS_BASE, addr, 0, 0) }
}

/// Sleep while `*word == expected` until woken by [`futex_wake`] or `timeout_ms`
/// elapses (0 = no timeout). `pi_owner` = tid holding the lock (priority
/// inheritance), 0 = none. Returns 0, or -11 (EAGAIN: value differed), -110
/// (ETIMEDOUT). Spurious wakeups are possible: always re-check the condition.
pub fn futex_wait(word: &core::sync::atomic::AtomicU32, expected: u32, timeout_ms: u64, pi_owner: u64) -> i64 {
    unsafe {
        syscall5(SYS_FUTEX_WAIT, word as *const _ as u64, expected as u64, timeout_ms, pi_owner, 0)
    }
}

/// Wake up to `n` waiters on `word` (u32::MAX = all). Returns the number woken.
pub fn futex_wake(word: &core::sync::atomic::AtomicU32, n: u32) -> i64 {
    unsafe { syscall3(SYS_FUTEX_WAKE, word as *const _ as u64, n as u64, 0) }
}

/// Restrict thread `tid` (0 = self) of this process to the CPUs in `mask`
/// (bit n = CPU n; 0 = any).
pub fn sched_setaffinity(tid: u64, mask: u64) -> i64 {
    unsafe { syscall3(SYS_SCHED_SETAFFINITY, tid, mask, 0) }
}

/// Current affinity mask of thread `tid` (0 = self); 0 = unrestricted.
pub fn sched_getaffinity(tid: u64) -> i64 {
    unsafe { syscall3(SYS_SCHED_SETAFFINITY, tid, u64::MAX, 0) }
}

/// Anonymous read-write mapping of `len` bytes (demand-zero). Returns the base
/// address or a negative errno.
pub fn mmap_anon(len: u64) -> i64 {
    unsafe { syscall5(SYS_MMAP, 0, len, 3, 0, 0) }
}

/// Unmap (and free) a range returned by [`mmap_anon`].
pub fn munmap(addr: u64, len: u64) -> i64 {
    unsafe { syscall3(SYS_MUNMAP, addr, len, 0) }
}

// ── Environment, exec, service notifications (syscalls 300-305) ──────────────
//
// The environment block lives in the kernel (NUL-terminated `KEY=VALUE`
// entries, at most `ENV_MAX_BYTES`), so these work in any program without
// capturing `envp` at `_start`; children inherit it by default.

/// Copy the raw environment block into `buf`; returns its full size (which may
/// exceed `buf.len()`, in which case only a prefix was copied) or a negative errno.
pub fn environ(buf: &mut [u8]) -> i64 {
    unsafe { syscall3(SYS_ENV_GET, buf.as_mut_ptr() as u64, buf.len() as u64, 0) }
}

/// Replace the whole environment block (NUL-separated `KEY=VALUE` entries).
pub fn env_set_block(block: &[u8]) -> i64 {
    unsafe { syscall3(SYS_ENV_SET, block.as_ptr() as u64, block.len() as u64, 0) }
}

/// Iterate the `KEY=VALUE` entries of a block read with [`environ`].
pub fn env_entries(block: &[u8]) -> impl Iterator<Item = (&[u8], &[u8])> {
    block.split(|&b| b == 0).filter(|e| !e.is_empty()).filter_map(|e| {
        let eq = e.iter().position(|&b| b == b'=')?;
        Some((&e[..eq], &e[eq + 1..]))
    })
}

/// Look `key` up; `buf` receives the block and the returned slice (the value)
/// points into it. None if unset.
pub fn getenv<'a>(key: &[u8], buf: &'a mut [u8]) -> Option<&'a [u8]> {
    let n = environ(buf);
    if n < 0 {
        return None;
    }
    let n = (n as usize).min(buf.len());
    let block: &'a [u8] = &buf[..n];
    env_entries(block).find(|(k, _)| *k == key).map(|(_, v)| v)
}

/// Rebuild the block without `key`, optionally appending `key=value`.
fn env_edit(key: &[u8], value: Option<&[u8]>) -> i64 {
    if key.is_empty() || key.contains(&b'=') || key.contains(&0) {
        return -22; // EINVAL
    }
    let mut cur = [0u8; ENV_MAX_BYTES];
    let n = environ(&mut cur);
    if n < 0 {
        return n;
    }
    let n = (n as usize).min(cur.len());
    let mut out = [0u8; ENV_MAX_BYTES];
    let mut len = 0usize;
    for (k, v) in env_entries(&cur[..n]) {
        if k == key {
            continue;
        }
        let need = k.len() + 1 + v.len() + 1;
        if len + need > out.len() {
            return -7; // E2BIG
        }
        out[len..len + k.len()].copy_from_slice(k);
        out[len + k.len()] = b'=';
        out[len + k.len() + 1..len + k.len() + 1 + v.len()].copy_from_slice(v);
        out[len + need - 1] = 0;
        len += need;
    }
    if let Some(v) = value {
        if v.contains(&0) {
            return -22;
        }
        let need = key.len() + 1 + v.len() + 1;
        if len + need > out.len() {
            return -7;
        }
        out[len..len + key.len()].copy_from_slice(key);
        out[len + key.len()] = b'=';
        out[len + key.len() + 1..len + key.len() + 1 + v.len()].copy_from_slice(v);
        out[len + need - 1] = 0;
        len += need;
    }
    env_set_block(&out[..len])
}

/// Set (or overwrite) `key=value` in this process's environment.
pub fn setenv(key: &[u8], value: &[u8]) -> i64 {
    env_edit(key, Some(value))
}

/// Remove `key` from this process's environment.
pub fn unsetenv(key: &[u8]) -> i64 {
    env_edit(key, None)
}

/// Replace this process's image in place (same pid, credentials, cwd, fds
/// minus close-on-exec). `argv` = NUL-separated, argv[0] = program (a bare
/// name is searched in `PATH`); `env` = None keeps the current environment.
/// Returns only on failure (negative errno).
pub fn execve(argv: &[u8], env: Option<&[u8]>) -> i64 {
    let (ep, el) = match env {
        Some(e) if !e.is_empty() => (e.as_ptr() as u64, e.len() as u64),
        _ => (0, 0),
    };
    unsafe { syscall5(SYS_EXECVE, argv.as_ptr() as u64, argv.len() as u64, ep, el, 0) }
}

/// Spawn a program with an argv and an optional environment (None = inherit).
/// Returns the child pid or a negative errno.
pub fn spawn_ex(argv: &[u8], env: Option<&[u8]>) -> i64 {
    let (ep, el) = match env {
        Some(e) if !e.is_empty() => (e.as_ptr() as u64, e.len() as u64),
        _ => (0, 0),
    };
    unsafe { syscall5(SYS_SPAWN_EX, argv.as_ptr() as u64, argv.len() as u64, ep, el, 0) }
}

/// Tell the service manager this service is ready (dependants may start).
pub fn svc_ready() -> i64 {
    unsafe { syscall3(SYS_SVC_NOTIFY, SVC_NOTIFY_READY, 0, 0) }
}

/// Service liveness heartbeat (required by units with `watchdog = N`).
pub fn svc_heartbeat() -> i64 {
    unsafe { syscall3(SYS_SVC_NOTIFY, SVC_NOTIFY_WATCHDOG, 0, 0) }
}

/// Mark `fd` close-on-exec (`on`) or not.
pub fn fd_set_cloexec(fd: i64, on: bool) -> i64 {
    unsafe { syscall3(SYS_FD_CLOEXEC, fd as u64, on as u64, 0) }
}
