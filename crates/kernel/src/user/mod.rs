//! User-space library stubs for MikroOS.
//!
//! These modules provide the building blocks that user programs running in
//! Ring 3 can use to communicate with the kernel.  The code is compiled into
//! the kernel binary itself so it is available to in-kernel ELF programs and
//! to the executor's built-in program stubs.

// x86 `int 0x80` wrappers for in-kernel Ring-3 stubs; nothing uses them on aarch64.
#[cfg(target_arch = "x86_64")]
pub mod syscall;
