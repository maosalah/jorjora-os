//! Functions to read and write control registers.

use bitflags::bitflags;

/// Various control flags modifying the basic operation of the CPU.
#[derive(Debug)]
pub struct Cr0;

bitflags! {
    /// Configuration flags of the [`Cr0`] register.
    #[repr(transparent)]
    #[derive(PartialEq, Eq, PartialOrd, Ord, Hash, Debug, Clone, Copy)]
    pub struct Cr0Flags: u64 {
        /// Enables protected mode.
        const PROTECTED_MODE_ENABLE = 1;
        /// Enables monitoring of the coprocessor, typical for x87 instructions.
        ///
        /// Controls (together with the [`TASK_SWITCHED`](Cr0Flags::TASK_SWITCHED)
        /// flag) whether a `wait` or `fwait` instruction should cause an `#NE` exception.
        const MONITOR_COPROCESSOR = 1 << 1;
        /// Force all x87 and MMX instructions to cause an `#NE` exception.
        const EMULATE_COPROCESSOR = 1 << 2;
        /// Automatically set to 1 on _hardware_ task switch.
        ///
        /// This flags allows lazily saving x87/MMX/SSE instructions on hardware context switches.
        const TASK_SWITCHED = 1 << 3;
        /// Indicates support of 387DX math coprocessor instructions.
        ///
        /// Always set on all recent x86 processors, cannot be cleared.
        const EXTENSION_TYPE = 1 << 4;
        /// Enables the native (internal) error reporting mechanism for x87 FPU errors.
        const NUMERIC_ERROR = 1 << 5;
        /// Controls whether supervisor-level writes to read-only pages are inhibited.
        ///
        /// When set, it is not possible to write to read-only pages from ring 0.
        const WRITE_PROTECT = 1 << 16;
        /// Enables automatic usermode alignment checking if [`RFlags::ALIGNMENT_CHECK`] is also set.
        const ALIGNMENT_MASK = 1 << 18;
        /// Ignored, should always be unset.
        ///
        /// Must be unset if [`CACHE_DISABLE`](Cr0Flags::CACHE_DISABLE) is unset.
        /// Older CPUs used this to control write-back/write-through cache strategy.
        const NOT_WRITE_THROUGH = 1 << 29;
        /// Disables some processor caches, specifics are model-dependent.
        const CACHE_DISABLE = 1 << 30;
        /// Enables paging.
        ///
        /// If this bit is set, [`PROTECTED_MODE_ENABLE`](Cr0Flags::PROTECTED_MODE_ENABLE) must be set.
        const PAGING = 1 << 31;
    }
}

impl Cr0Flags {
    #[deprecated = "use the safe `from_bits_retain` method instead"]
    /// Convert from underlying bit representation, preserving all bits (even those not corresponding to a defined flag).
    pub const unsafe fn from_bits_unchecked(bits: u64) -> Self {
        Self::from_bits_retain(bits)
    }
}

/// Contains the Page Fault Linear Address (PFLA).
///
/// When a page fault occurs, the CPU sets this register to the faulting virtual address.
#[derive(Debug)]
pub struct Cr2;

/// Contains the physical address of the highest-level page table.
#[derive(Debug)]
pub struct Cr3;

bitflags! {
    /// Controls cache settings for the highest-level page table.
    ///
    /// Unused if paging is disabled or if [`PCID`](Cr4Flags::PCID) is enabled.
    #[derive(PartialEq, Eq, PartialOrd, Ord, Hash, Debug, Clone, Copy)]
    pub struct Cr3Flags: u64 {
        /// Use a writethrough cache policy for the table (otherwise a writeback policy is used).
        const PAGE_LEVEL_WRITETHROUGH = 1 << 3;
        /// Disable caching for the table.
        const PAGE_LEVEL_CACHE_DISABLE = 1 << 4;
    }
}

impl Cr3Flags {
    #[deprecated = "use the safe `from_bits_retain` method instead"]
    /// Convert from underlying bit representation, preserving all bits (even those not corresponding to a defined flag).
    pub const unsafe fn from_bits_unchecked(bits: u64) -> Self {
        Self::from_bits_retain(bits)
    }
}

/// Contains various control flags that enable architectural extensions, and
/// indicate support for specific processor capabilities.
#[derive(Debug)]
pub struct Cr4;

bitflags! {
    /// Configuration flags of the [`Cr4`] register.
    #[repr(transparent)]
    #[derive(PartialEq, Eq, PartialOrd, Ord, Hash, Debug, Clone, Copy)]
    pub struct Cr4Flags: u64 {
        /// Enables hardware-supported performance enhancements for software running in
        /// virtual-8086 mode.
        const VIRTUAL_8086_MODE_EXTENSIONS = 1;
        /// Enables support for protected-mode virtual interrupts.
        const PROTECTED_MODE_VIRTUAL_INTERRUPTS = 1 << 1;
        /// When set, only privilege-level 0 can execute the `RDTSC` or `RDTSCP` instructions.
        const TIMESTAMP_DISABLE = 1 << 2;
        /// Enables I/O breakpoint capability and enforces treatment of `DR4` and `DR5` registers
        /// as reserved.
        const DEBUGGING_EXTENSIONS = 1 << 3;
        /// Enables the use of 4MB physical frames; ignored if
        /// [`PHYSICAL_ADDRESS_EXTENSION`](Cr4Flags::PHYSICAL_ADDRESS_EXTENSION)
        /// is set (so always ignored in long mode).
        const PAGE_SIZE_EXTENSION = 1 << 4;
        /// Enables physical address extensions and 2MB physical frames. Required in long mode.
        const PHYSICAL_ADDRESS_EXTENSION = 1 << 5;
        /// Enables the machine-check exception mechanism.
        const MACHINE_CHECK_EXCEPTION = 1 << 6;
        /// Enables the global page feature, allowing some page translations to
        /// be marked as global (see [`PageTableFlags::GLOBAL`]).
        const PAGE_GLOBAL = 1 << 7;
        /// Allows software running at any privilege level to use the `RDPMC` instruction.
        const PERFORMANCE_MONITOR_COUNTER = 1 << 8;
        /// Enables the use of legacy SSE instructions; allows using `FXSAVE`/`FXRSTOR` for saving
        /// processor state of 128-bit media instructions.
        const OSFXSR = 1 << 9;
        /// Enables the SIMD floating-point exception (`#XF`) for handling unmasked 256-bit and
        /// 128-bit media floating-point errors.
        const OSXMMEXCPT_ENABLE = 1 << 10;
        /// Prevents the execution of the `SGDT`, `SIDT`, `SLDT`, `SMSW`, and `STR` instructions by
        /// user-mode software.
        const USER_MODE_INSTRUCTION_PREVENTION = 1 << 11;
        /// Enables 5-level paging on supported CPUs (Intel Only).
        const L5_PAGING = 1 << 12;
        /// Enables VMX instructions (Intel Only).
        const VIRTUAL_MACHINE_EXTENSIONS = 1 << 13;
        /// Enables SMX instructions (Intel Only).
        const SAFER_MODE_EXTENSIONS = 1 << 14;
        /// Enables software running in 64-bit mode at any privilege level to read and write
        /// the FS.base and GS.base hidden segment register state.
        const FSGSBASE = 1 << 16;
        /// Enables process-context identifiers (PCIDs).
        const PCID = 1 << 17;
        /// Enables extended processor state management instructions, including `XGETBV` and `XSAVE`.
        const OSXSAVE = 1 << 18;
        /// Enables the Key Locker feature (Intel Only).
        ///
        /// This enables creation and use of opaque AES key handles; see the
        /// [Intel Key Locker Specification](https://software.intel.com/content/www/us/en/develop/download/intel-key-locker-specification.html)
        /// for more information.
        const KEY_LOCKER = 1 << 19;
        /// Prevents the execution of instructions that reside in pages accessible by user-mode
        /// software when the processor is in supervisor-mode.
        const SUPERVISOR_MODE_EXECUTION_PROTECTION = 1 << 20;
        /// Enables restrictions for supervisor-mode software when reading data from user-mode
        /// pages.
        const SUPERVISOR_MODE_ACCESS_PREVENTION = 1 << 21;
        /// Enables protection keys for user-mode pages.
        ///
        /// Also enables access to the PKRU register (via the `RDPKRU`/`WRPKRU`
        /// instructions) to set user-mode protection key access controls.
        const PROTECTION_KEY_USER = 1 << 22;
        /// Alias for [`PROTECTION_KEY_USER`](Cr4Flags::PROTECTION_KEY_USER)
        #[deprecated(since = "0.14.5", note = "use `PROTECTION_KEY_USER` instead")]
        const PROTECTION_KEY = 1 << 22;
        /// Enables Control-flow Enforcement Technology (CET)
        ///
        /// This enables the shadow stack feature, ensuring return addresses read
        /// via `RET` and `IRET` have not been corrupted.
        const CONTROL_FLOW_ENFORCEMENT = 1 << 23;
        /// Enables protection keys for supervisor-mode pages (Intel Only).
        ///
        /// Also enables the `IA32_PKRS` MSR to set supervisor-mode protection
        /// key access controls.
        const PROTECTION_KEY_SUPERVISOR = 1 << 24;
    }
}

impl Cr4Flags {
    #[deprecated = "use the safe `from_bits_retain` method instead"]
    /// Convert from underlying bit representation, preserving all bits (even those not corresponding to a defined flag).
    pub const unsafe fn from_bits_unchecked(bits: u64) -> Self {
        Self::from_bits_retain(bits)
    }
}

#[cfg(feature = "instructions")]
mod aarch64 {
    use super::*;
    use crate::{structures::paging::PhysFrame, PhysAddr, VirtAddr};
    use core::arch::asm;

    // CR0/CR4 have no aarch64 counterpart the kernel needs to change (write
    // protection, SMEP/SMAP-equivalents are fixed in SCTLR_EL1 / PXN at boot):
    // reads report the protections that are in effect, writes are ignored.

    impl Cr0 {
        /// PROTECTED_MODE | PAGING | WRITE_PROTECT (always in effect).
        #[inline]
        pub fn read() -> Cr0Flags {
            Cr0Flags::from_bits_truncate(Self::read_raw())
        }

        /// Raw value matching [`Cr0::read`].
        #[inline]
        pub fn read_raw() -> u64 {
            (Cr0Flags::PROTECTED_MODE_ENABLE | Cr0Flags::PAGING | Cr0Flags::WRITE_PROTECT).bits()
        }

        /// Ignored.
        #[inline]
        pub unsafe fn write(_flags: Cr0Flags) {}

        /// Ignored.
        #[inline]
        pub unsafe fn write_raw(_value: u64) {}

        /// Ignored.
        #[inline]
        pub unsafe fn update<F: FnOnce(&mut Cr0Flags)>(f: F) {
            let mut flags = Self::read();
            f(&mut flags);
        }
    }

    impl Cr2 {
        /// The faulting address of the last abort (FAR_EL1).
        #[inline]
        pub fn read() -> VirtAddr {
            VirtAddr::new_truncate(Self::read_raw())
        }

        /// FAR_EL1.
        #[inline]
        pub fn read_raw() -> u64 {
            let v: u64;
            unsafe { asm!("mrs {}, far_el1", out(reg) v, options(nomem, nostack, preserves_flags)) };
            v
        }
    }

    impl Cr3 {
        /// The active user/low-half translation table (TTBR0_EL1).
        #[inline]
        pub fn read() -> (PhysFrame, Cr3Flags) {
            let (frame, _) = Self::read_raw();
            (frame, Cr3Flags::empty())
        }

        /// TTBR0_EL1 base address and ASID.
        #[inline]
        pub fn read_raw() -> (PhysFrame, u16) {
            let v: u64;
            unsafe { asm!("mrs {}, ttbr0_el1", out(reg) v, options(nomem, nostack, preserves_flags)) };
            let addr = PhysAddr::new(v & 0x0000_ffff_ffff_f000);
            (PhysFrame::containing_address(addr), (v >> 48) as u16)
        }

        /// Switch TTBR0_EL1. Like a CR3 load this drops the old space's
        /// (non-global) translations: there are no ASIDs yet, so all of them.
        #[inline]
        pub unsafe fn write(frame: PhysFrame, _flags: Cr3Flags) {
            let pa = frame.start_address().as_u64();
            unsafe {
                asm!(
                    "dsb ishst",
                    "msr ttbr0_el1, {}",
                    "isb",
                    "tlbi vmalle1is",
                    "dsb ish",
                    "isb",
                    in(reg) pa,
                    options(nostack, preserves_flags)
                );
            }
        }
    }

    impl Cr4 {
        /// The protections that are in effect (PXN for user pages, PAN-less).
        #[inline]
        pub fn read() -> Cr4Flags {
            Cr4Flags::from_bits_truncate(Self::read_raw())
        }

        /// PAE | PGE | OSFXSR | OSXMMEXCPT (FP/SIMD enabled).
        #[inline]
        pub fn read_raw() -> u64 {
            (Cr4Flags::PHYSICAL_ADDRESS_EXTENSION
                | Cr4Flags::PAGE_GLOBAL
                | Cr4Flags::OSFXSR
                | Cr4Flags::OSXMMEXCPT_ENABLE)
                .bits()
        }

        /// Ignored.
        #[inline]
        pub unsafe fn write(_flags: Cr4Flags) {}

        /// Ignored.
        #[inline]
        pub unsafe fn write_raw(_value: u64) {}

        /// Ignored.
        #[inline]
        pub unsafe fn update<F: FnOnce(&mut Cr4Flags)>(f: F) {
            let mut flags = Self::read();
            f(&mut flags);
        }
    }
}
