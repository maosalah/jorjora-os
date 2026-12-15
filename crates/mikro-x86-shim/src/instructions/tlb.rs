//! TLB maintenance. The kernel's TTBR0 tables carry no ASIDs yet, so every
//! invalidation covers all ASIDs, inner-shareable (all CPUs).

use crate::VirtAddr;
use core::arch::asm;

/// Invalidate the translation for the page containing `addr`.
#[inline]
pub fn flush(addr: VirtAddr) {
    let page = (addr.as_u64() >> 12) & ((1 << 44) - 1);
    unsafe {
        asm!("dsb ishst", "tlbi vaae1is, {}", "dsb ish", "isb", in(reg) page, options(nostack, preserves_flags));
    }
}

/// Invalidate all EL1&0 translations.
#[inline]
pub fn flush_all() {
    unsafe {
        asm!("dsb ishst", "tlbi vmalle1is", "dsb ish", "isb", options(nostack, preserves_flags));
    }
}
