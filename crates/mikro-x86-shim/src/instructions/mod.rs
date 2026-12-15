#![cfg(feature = "instructions")]

//! aarch64 equivalents of the `x86_64::instructions` the kernel uses.

pub mod interrupts;
pub mod port;
pub mod tlb;

use core::arch::asm;

/// Wait for an interrupt (`wfi`; x86 `hlt`).
#[inline]
pub fn hlt() {
    unsafe {
        asm!("wfi", options(nomem, nostack, preserves_flags));
    }
}

/// `nop`.
#[inline]
pub fn nop() {
    unsafe {
        asm!("nop", options(nomem, nostack, preserves_flags));
    }
}
