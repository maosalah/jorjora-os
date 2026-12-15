//! CPU-local primitives: interrupt masking, idle, barriers, counters.
//! The aarch64 counterparts of `x86_64::instructions::{interrupts, hlt}`.

use core::arch::asm;

#[inline]
pub fn interrupts_enabled() -> bool {
    let daif: u64;
    unsafe { asm!("mrs {}, daif", out(reg) daif, options(nomem, nostack, preserves_flags)) };
    daif & (1 << 7) == 0
}

#[inline]
pub fn enable_interrupts() {
    unsafe { asm!("msr daifclr, #2", options(nomem, nostack, preserves_flags)) };
}

#[inline]
pub fn disable_interrupts() {
    unsafe { asm!("msr daifset, #2", options(nomem, nostack, preserves_flags)) };
}

/// Run `f` with IRQs masked, restoring the previous state afterwards.
#[inline]
pub fn without_interrupts<R>(f: impl FnOnce() -> R) -> R {
    let was = interrupts_enabled();
    if was {
        disable_interrupts();
    }
    let r = f();
    if was {
        enable_interrupts();
    }
    r
}

/// Wait for an interrupt (the `hlt` of aarch64).
#[inline]
pub fn wfi() {
    unsafe { asm!("wfi", options(nomem, nostack, preserves_flags)) };
}

/// Virtual counter (CNTVCT_EL0) and its frequency.
#[inline]
pub fn counter() -> u64 {
    let v: u64;
    unsafe { asm!("isb", "mrs {}, cntvct_el0", out(reg) v, options(nomem, nostack)) };
    v
}

#[inline]
pub fn counter_freq() -> u64 {
    let v: u64;
    unsafe { asm!("mrs {}, cntfrq_el0", out(reg) v, options(nomem, nostack)) };
    v
}

/// Busy-wait `us` microseconds on the generic counter (no device access, so
/// no hypervisor exits — unlike x86's port-0x80 delay).
pub fn delay_us(us: u64) {
    let end = counter() + counter_freq() * us / 1_000_000;
    while counter() < end {
        core::hint::spin_loop();
    }
}
