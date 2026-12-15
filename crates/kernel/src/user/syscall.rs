//! User-space syscall stubs for MikroOS.
//!
//! These functions issue `int 0x80` using the MikroOS register ABI:
//!
//! ```text
//!   rax = syscall_num
//!   rdi = arg0,  rsi = arg1,  rdx = arg2
//!   r10 = arg3,  r8  = arg4,  r9  = arg5
//!   return value in rax (negative → error code)
//! ```
//!
//! Link or include this module into any Ring-3 program that targets MikroOS.

use core::arch::asm;

// ── Syscall numbers ──────────────────────────────────────────────────────────

/// Syscall number constants, re-exported from the shared ABI crate under the
/// short names this module's wrappers use (single source of truth).
pub mod nr {
    pub use mikro_abi::{
        SYS_CHDIR as CHDIR, SYS_CHMOD as CHMOD, SYS_CHOWN as CHOWN, SYS_CLOSE as CLOSE,
        SYS_EXEC as EXEC, SYS_EXIT as EXIT, SYS_FORK as FORK, SYS_FSTAT as FSTAT,
        SYS_GETCWD as GETCWD, SYS_GETGID as GETGID, SYS_GETPID as GETPID, SYS_GETPPID as GETPPID,
        SYS_GETUID as GETUID, SYS_IOCTL as IOCTL, SYS_KILL as KILL, SYS_MKDIR as MKDIR,
        SYS_OPEN as OPEN, SYS_PROCINFO as PROCINFO, SYS_READ as READ, SYS_READDIR as READDIR,
        SYS_RMDIR as RMDIR, SYS_SEEK as SEEK, SYS_SLEEP as SLEEP, SYS_STAT as STAT,
        SYS_SYSINFO as SYSINFO, SYS_UNAME as UNAME, SYS_UNLINK as UNLINK, SYS_WAIT as WAIT,
        SYS_WRITE as WRITE, SYS_YIELD as YIELD,
    };
}

pub mod ioctl {
    pub use mikro_abi::{
        DEV_CLASS_DISPLAY, DEV_CLASS_INPUT, DEV_CLASS_NETWORK, DEV_CLASS_SERIAL, DEV_CLASS_STORAGE,
        DEV_CLASS_SYSTEM, DEV_CLASS_UNKNOWN, IOCTL_DRIVER_CLAIM as DRIVER_CLAIM,
        IOCTL_DRIVER_INFO as DRIVER_INFO, IOCTL_DRIVER_RELEASE as DRIVER_RELEASE,
    };
}

// Boundary structs come from the shared ABI crate. This used to define a stale
// 32-byte `Stat` (no mtime/atime/ctime) — the exact drift the shared crate fixes.
pub use mikro_abi::{DirEntry, ProcInfo, Stat};

// ── Raw syscall wrappers ─────────────────────────────────────────────────────

/// Issue `int 0x80` with no arguments.
#[inline(always)]
pub unsafe fn syscall0(num: u64) -> i64 {
    let ret: i64;
    asm!(
        "int 0x80",
        in("rax") num,
        lateout("rax") ret,
        options(nostack, preserves_flags),
    );
    ret
}

/// Issue `int 0x80` with one argument.
#[inline(always)]
pub unsafe fn syscall1(num: u64, arg0: u64) -> i64 {
    let ret: i64;
    asm!(
        "int 0x80",
        in("rax") num,
        in("rdi") arg0,
        lateout("rax") ret,
        options(nostack, preserves_flags),
    );
    ret
}

/// Issue `int 0x80` with two arguments.
#[inline(always)]
pub unsafe fn syscall2(num: u64, arg0: u64, arg1: u64) -> i64 {
    let ret: i64;
    asm!(
        "int 0x80",
        in("rax") num,
        in("rdi") arg0,
        in("rsi") arg1,
        lateout("rax") ret,
        options(nostack, preserves_flags),
    );
    ret
}

/// Issue `int 0x80` with three arguments.
#[inline(always)]
pub unsafe fn syscall3(num: u64, arg0: u64, arg1: u64, arg2: u64) -> i64 {
    let ret: i64;
    asm!(
        "int 0x80",
        in("rax") num,
        in("rdi") arg0,
        in("rsi") arg1,
        in("rdx") arg2,
        lateout("rax") ret,
        options(nostack, preserves_flags),
    );
    ret
}

/// Issue `int 0x80` with four arguments (arg3 goes in r10, per ABI).
#[inline(always)]
pub unsafe fn syscall4(num: u64, arg0: u64, arg1: u64, arg2: u64, arg3: u64) -> i64 {
    let ret: i64;
    asm!(
        "int 0x80",
        in("rax") num,
        in("rdi") arg0,
        in("rsi") arg1,
        in("rdx") arg2,
        in("r10") arg3,
        lateout("rax") ret,
        options(nostack, preserves_flags),
    );
    ret
}

/// Issue `int 0x80` with five arguments.
#[inline(always)]
pub unsafe fn syscall5(num: u64, arg0: u64, arg1: u64, arg2: u64, arg3: u64, arg4: u64) -> i64 {
    let ret: i64;
    asm!(
        "int 0x80",
        in("rax") num,
        in("rdi") arg0,
        in("rsi") arg1,
        in("rdx") arg2,
        in("r10") arg3,
        in("r8") arg4,
        lateout("rax") ret,
        options(nostack, preserves_flags),
    );
    ret
}

// ── High-level wrappers ──────────────────────────────────────────────────────

/// Terminate the calling process with `exit_code`.
///
/// This call never returns.
pub fn exit(exit_code: i32) -> ! {
    unsafe { syscall1(nr::EXIT, exit_code as u64) };
    // The kernel should have terminated us; spin as a safety net.
    loop {}
}

/// Write `buf` to file descriptor `fd`.  Returns the number of bytes written
/// or a negative error code.
pub fn write(fd: i32, buf: &[u8]) -> isize {
    unsafe {
        syscall3(
            nr::WRITE,
            fd as u64,
            buf.as_ptr() as u64,
            buf.len() as u64,
        ) as isize
    }
}

/// Open a NUL-terminated path buffer.
pub fn open(path_nul: &[u8], flags: i32) -> i32 {
    if path_nul.last().copied() != Some(0) {
        return -22;
    }
    unsafe { syscall2(nr::OPEN, path_nul.as_ptr() as u64, flags as u64) as i32 }
}

pub fn close(fd: i32) -> i32 {
    unsafe { syscall1(nr::CLOSE, fd as u64) as i32 }
}

/// Read up to `buf.len()` bytes from `fd` into `buf`.  Returns bytes read or
/// a negative error code.  May return `-11` (EAGAIN) if the source is not
/// ready; the caller should `yield_now` and retry.
pub fn read(fd: i32, buf: &mut [u8]) -> isize {
    unsafe {
        syscall3(
            nr::READ,
            fd as u64,
            buf.as_mut_ptr() as u64,
            buf.len() as u64,
        ) as isize
    }
}

pub fn seek(fd: i32, offset: i64, whence: i32) -> isize {
    unsafe { syscall3(nr::SEEK, fd as u64, offset as u64, whence as u64) as isize }
}

/// Stat a NUL-terminated path buffer.
pub fn stat(path_nul: &[u8], out: &mut Stat) -> i32 {
    if path_nul.last().copied() != Some(0) {
        return -22;
    }
    unsafe { syscall2(nr::STAT, path_nul.as_ptr() as u64, out as *mut Stat as u64) as i32 }
}

pub fn fstat(fd: i32, out: &mut Stat) -> i32 {
    unsafe { syscall2(nr::FSTAT, fd as u64, out as *mut Stat as u64) as i32 }
}

/// Read one directory entry from a NUL-terminated path buffer.
pub fn readdir(path_nul: &[u8], index: usize, out: &mut DirEntry) -> i32 {
    if path_nul.last().copied() != Some(0) {
        return -22;
    }
    unsafe {
        syscall3(
            nr::READDIR,
            path_nul.as_ptr() as u64,
            index as u64,
            out as *mut DirEntry as u64,
        ) as i32
    }
}

pub fn procinfo(index: usize, out: &mut ProcInfo) -> i32 {
    unsafe { syscall2(nr::PROCINFO, index as u64, out as *mut ProcInfo as u64) as i32 }
}

pub fn wait(pid: u64) -> i64 {
    unsafe { syscall1(nr::WAIT, pid) }
}

/// Yield the CPU to the next scheduled process.
pub fn yield_now() {
    unsafe { syscall0(nr::YIELD) };
}

/// Sleep for `ticks` system timer ticks.
pub fn sleep(ticks: u64) {
    unsafe { syscall1(nr::SLEEP, ticks) };
}

/// Return the current process ID.
pub fn getpid() -> u64 {
    unsafe { syscall0(nr::GETPID) as u64 }
}

/// Write a UTF-8 string to stdout (fd 1).
pub fn print(s: &str) -> isize {
    write(1, s.as_bytes())
}

/// Write a UTF-8 string followed by a newline to stdout (fd 1).
pub fn println(s: &str) -> isize {
    let r = write(1, s.as_bytes());
    write(1, b"\n");
    r
}
