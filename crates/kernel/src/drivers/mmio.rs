//! Device-register access.
//!
//! x86_64: plain volatile loads/stores.
//!
//! aarch64: a trapped MMIO access is emulated by the hypervisor (HVF, KVM)
//! from the abort syndrome, which only describes single-register loads and
//! stores *without* address writeback. LLVM is free to turn a volatile
//! access in a loop into `ldr w0, [x1, #4]!` or a pair access, which then
//! aborts the VM ("isv" assertion). So on aarch64 the 1/2/4/8-byte accesses
//! are pinned to `ldrb/ldrh/ldr [xN]` with inline asm, as Linux's `readl`
//! does. Wider values (DMA descriptors in RAM, never trapped) fall back to
//! volatile.

#[inline(always)]
pub unsafe fn read<T: Copy>(p: *const T) -> T {
    #[cfg(target_arch = "aarch64")]
    unsafe {
        let a = p as u64;
        match core::mem::size_of::<T>() {
            1 => {
                let v: u32;
                core::arch::asm!("ldrb {0:w}, [{1}]", out(reg) v, in(reg) a, options(nostack, readonly, preserves_flags));
                return core::mem::transmute_copy(&(v as u8));
            }
            2 => {
                let v: u32;
                core::arch::asm!("ldrh {0:w}, [{1}]", out(reg) v, in(reg) a, options(nostack, readonly, preserves_flags));
                return core::mem::transmute_copy(&(v as u16));
            }
            4 => {
                let v: u32;
                core::arch::asm!("ldr {0:w}, [{1}]", out(reg) v, in(reg) a, options(nostack, readonly, preserves_flags));
                return core::mem::transmute_copy(&v);
            }
            8 => {
                let v: u64;
                core::arch::asm!("ldr {0}, [{1}]", out(reg) v, in(reg) a, options(nostack, readonly, preserves_flags));
                return core::mem::transmute_copy(&v);
            }
            _ => {}
        }
    }
    unsafe { core::ptr::read_volatile(p) }
}

#[inline(always)]
pub unsafe fn write<T: Copy>(p: *mut T, v: T) {
    #[cfg(target_arch = "aarch64")]
    unsafe {
        let a = p as u64;
        match core::mem::size_of::<T>() {
            1 => {
                let x: u8 = core::mem::transmute_copy(&v);
                core::arch::asm!("strb {0:w}, [{1}]", in(reg) x as u32, in(reg) a, options(nostack, preserves_flags));
                return;
            }
            2 => {
                let x: u16 = core::mem::transmute_copy(&v);
                core::arch::asm!("strh {0:w}, [{1}]", in(reg) x as u32, in(reg) a, options(nostack, preserves_flags));
                return;
            }
            4 => {
                let x: u32 = core::mem::transmute_copy(&v);
                core::arch::asm!("str {0:w}, [{1}]", in(reg) x, in(reg) a, options(nostack, preserves_flags));
                return;
            }
            8 => {
                let x: u64 = core::mem::transmute_copy(&v);
                core::arch::asm!("str {0}, [{1}]", in(reg) x, in(reg) a, options(nostack, preserves_flags));
                return;
            }
            _ => {}
        }
    }
    unsafe { core::ptr::write_volatile(p, v) }
}
