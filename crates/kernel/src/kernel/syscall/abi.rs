//! Syscall ABI: numbers, error codes, and shared limits/flags.
//!
//! The *stable boundary definitions* between user processes and the kernel — the
//! things both sides must agree on — now live in the shared [`mikro_abi`] crate so
//! the kernel, the Ring-3 `userland/` programs, and the Ring-3 `gui/` stack all
//! import one source of truth (see `crates/mikro-abi`). This module re-exports the
//! numbers/limits/flags the kernel uses and keeps the kernel-only error type
//! (`SyscallError`) and its conversions here, since user code never sees it.

use crate::kernel::security::SecurityError;

// Re-export the shared ABI surface so existing `super::abi::*` call sites keep
// compiling unchanged. The boundary `#[repr(C)]` structs are imported directly by
// the per-subsystem syscall modules (e.g. `use mikro_abi::Stat as SysStat`).
pub use mikro_abi::{
    SyscallNumber, IOCTL_DRIVER_CLAIM, IOCTL_DRIVER_INFO, IOCTL_DRIVER_RELEASE, MAX_FDS_PER_PROCESS,
    MAX_IO_SIZE, MAX_PATH_LEN, O_ACCMODE, O_APPEND, O_CREAT, O_RDONLY, O_RDWR, O_TRUNC, O_WRONLY,
    USER_TOP,
};

// ============================================================
// Syscall Return Values
// ============================================================

/// Syscall result type. The error type is kernel-internal (user code only ever
/// sees the negative `i64` it maps to), so it stays here rather than in the ABI.
pub type SyscallResult = Result<i64, SyscallError>;

/// Syscall error codes (negative values in return)
#[derive(Debug, Clone, Copy)]
#[repr(i64)]
pub enum SyscallError {
    /// Success
    Success = 0,
    /// Operation not permitted
    EPERM = -1,
    /// No such file or directory
    ENOENT = -2,
    /// No such process
    ESRCH = -3,
    /// Interrupted system call
    EINTR = -4,
    /// I/O error
    EIO = -5,
    /// No such device or address
    ENXIO = -6,
    /// Argument list too long
    E2BIG = -7,
    /// Exec format error
    ENOEXEC = -8,
    /// Bad file number
    EBADF = -9,
    /// No child processes
    ECHILD = -10,
    /// Try again
    EAGAIN = -11,
    /// Out of memory
    ENOMEM = -12,
    /// Permission denied
    EACCES = -13,
    /// Bad address
    EFAULT = -14,
    /// Device or resource busy
    EBUSY = -16,
    /// File exists
    EEXIST = -17,
    /// Not a directory
    ENOTDIR = -20,
    /// Is a directory
    EISDIR = -21,
    /// Invalid argument
    EINVAL = -22,
    /// File table overflow
    ENFILE = -23,
    /// Too many open files
    EMFILE = -24,
    /// Message too long
    EMSGSIZE = -36,
    /// Function not implemented
    ENOSYS = -38,
    /// Directory not empty
    ENOTEMPTY = -39,
    /// Illegal seek (e.g. seek on a socket)
    ESPIPE = -29,
    /// Protocol not supported
    EPROTONOSUPPORT = -93,
    /// Socket operation on non-socket
    ENOTSOCK = -88,
    /// Transport endpoint is not connected
    ENOTCONN = -107,
    /// Connection refused
    ECONNREFUSED = -111,
    /// Connection reset by peer
    ECONNRESET = -104,
    /// Connection timed out
    ETIMEDOUT = -110,
    /// Network is unreachable
    ENETUNREACH = -101,
    /// Disk quota exceeded
    EDQUOT = -122,
    /// File too large
    EFBIG = -27,
}

impl From<SecurityError> for SyscallError {
    fn from(e: SecurityError) -> Self {
        match e {
            SecurityError::PermissionDenied => SyscallError::EPERM,
            SecurityError::InvalidContext => SyscallError::ESRCH,
            SecurityError::InvalidCapability => SyscallError::EPERM,
            SecurityError::AccessViolation => SyscallError::EACCES,
            SecurityError::PrivilegeRequired => SyscallError::EPERM,
        }
    }
}
