//! Model-specific registers. aarch64 has none; the two the kernel touches map
//! onto system registers:
//! - `IA32_FS_BASE` (user thread pointer) = TPIDR_EL0,
//! - `IA32_EFER` reads as LME|LMA|NXE (long mode + no-execute: in effect).
//! Every other MSR reads 0 and ignores writes.

use core::arch::asm;

/// A model specific register.
#[derive(Debug)]
pub struct Msr(u32);

const IA32_EFER: u32 = 0xC000_0080;
const IA32_FS_BASE: u32 = 0xC000_0100;

impl Msr {
    /// Create an instance from a register.
    #[inline]
    pub const fn new(reg: u32) -> Msr {
        Msr(reg)
    }

    /// Read 64 bits msr register.
    #[inline]
    pub unsafe fn read(&self) -> u64 {
        match self.0 {
            IA32_FS_BASE => {
                let v: u64;
                unsafe { asm!("mrs {}, tpidr_el0", out(reg) v, options(nomem, nostack, preserves_flags)) };
                v
            }
            IA32_EFER => (1 << 8) | (1 << 10) | (1 << 11),
            _ => 0,
        }
    }

    /// Write 64 bits to msr register.
    #[inline]
    pub unsafe fn write(&mut self, value: u64) {
        if self.0 == IA32_FS_BASE {
            unsafe { asm!("msr tpidr_el0, {}", in(reg) value, options(nomem, nostack, preserves_flags)) };
        }
    }
}
