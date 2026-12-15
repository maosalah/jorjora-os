//! IRQ masking via DAIF.I (FIQs are unused; debug/SError stay as they are).

use core::arch::asm;

/// Are IRQs unmasked?
#[inline]
pub fn are_enabled() -> bool {
    let daif: u64;
    unsafe { asm!("mrs {}, daif", out(reg) daif, options(nomem, nostack, preserves_flags)) };
    daif & (1 << 7) == 0
}

/// Unmask IRQs.
#[inline]
pub fn enable() {
    unsafe { asm!("msr daifclr, #2", options(nomem, nostack, preserves_flags)) };
}

/// Mask IRQs.
#[inline]
pub fn disable() {
    unsafe { asm!("msr daifset, #2", options(nomem, nostack, preserves_flags)) };
}

/// Run `f` with IRQs masked, restoring the previous state.
#[inline]
pub fn without_interrupts<F, R>(f: F) -> R
where
    F: FnOnce() -> R,
{
    let saved = are_enabled();
    if saved {
        disable();
    }
    let ret = f();
    if saved {
        enable();
    }
    ret
}

/// Unmask IRQs and wait for one (x86 `sti; hlt`). A pending IRQ is taken
/// right after the unmask, before `wfi`, and `wfi` also returns immediately
/// if one is still pending, so no wakeup is lost.
#[inline]
pub fn enable_and_hlt() {
    unsafe { asm!("msr daifclr, #2", "wfi", options(nomem, nostack, preserves_flags)) };
}

/// Breakpoint (`brk`; x86 `int3`).
#[inline]
pub fn int3() {
    unsafe { asm!("brk #0", options(nomem, nostack)) };
}
