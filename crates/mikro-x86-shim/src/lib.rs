//! aarch64 stand-in for the `x86_64` crate (vendored from 0.14.13).
//!
//! The MikroOS kernel was written against `x86_64`'s API. On aarch64 the
//! kernel does `extern crate mikro_x86_shim as x86_64;`, so the same paths
//! resolve here instead:
//! - `addr`, `structures::paging` (frames, pages, the 4-level mapper) are the
//!   original code: ARMv8's 4 KiB-granule 48-bit tables have exactly x86-64's
//!   geometry (4 levels × 512 entries). Only `PageTableEntry` differs — it
//!   stores a VMSAv8-64 descriptor and translates `PageTableFlags` in and out
//!   (see `structures/paging/page_table.rs`).
//! - `instructions` / `registers` keep their names but are aarch64:
//!   interrupts = DAIF.I, `hlt` = `wfi`, `tlb` = `tlbi`, `Cr3` = TTBR0_EL1,
//!   `Cr2` = FAR_EL1, FS_BASE = TPIDR_EL0, `Port` = QEMU `virt`'s PCI I/O
//!   window (with the 0xCF8/0xCFC config mechanism emulated over ECAM).
//! - The GDT/IDT/TSS/segmentation modules are gone: the kernel replaces those
//!   subsystems wholesale on aarch64.
//! This crate provides x86_64 specific functions and data structures,
//! and access to various system registers.

#![cfg_attr(not(test), no_std)]
#![cfg_attr(feature = "const_fn", feature(const_mut_refs))] // GDT add_entry()
#![cfg_attr(feature = "step_trait", feature(step_trait))]
#![deny(missing_debug_implementations)]
#![deny(unsafe_op_in_unsafe_fn)]

pub use crate::addr::{align_down, align_up, PhysAddr, VirtAddr};

pub mod addr;
pub mod instructions;
pub mod registers;
pub mod structures;

/// Represents a protection ring level.
#[derive(Debug, Copy, Clone, PartialEq, Eq, Hash)]
#[repr(u8)]
pub enum PrivilegeLevel {
    /// Privilege-level 0 (most privilege): This level is used by critical system-software
    /// components that require direct access to, and control over, all processor and system
    /// resources. This can include BIOS, memory-management functions, and interrupt handlers.
    Ring0 = 0,

    /// Privilege-level 1 (moderate privilege): This level is used by less-critical system-
    /// software services that can access and control a limited scope of processor and system
    /// resources. Software running at these privilege levels might include some device drivers
    /// and library routines. The actual privileges of this level are defined by the
    /// operating system.
    Ring1 = 1,

    /// Privilege-level 2 (moderate privilege): Like level 1, this level is used by
    /// less-critical system-software services that can access and control a limited scope of
    /// processor and system resources. The actual privileges of this level are defined by the
    /// operating system.
    Ring2 = 2,

    /// Privilege-level 3 (least privilege): This level is used by application software.
    /// Software running at privilege-level 3 is normally prevented from directly accessing
    /// most processor and system resources. Instead, applications request access to the
    /// protected processor and system resources by calling more-privileged service routines
    /// to perform the accesses.
    Ring3 = 3,
}

impl PrivilegeLevel {
    /// Creates a `PrivilegeLevel` from a numeric value. The value must be in the range 0..4.
    ///
    /// This function panics if the passed value is >3.
    #[inline]
    pub const fn from_u16(value: u16) -> PrivilegeLevel {
        match value {
            0 => PrivilegeLevel::Ring0,
            1 => PrivilegeLevel::Ring1,
            2 => PrivilegeLevel::Ring2,
            3 => PrivilegeLevel::Ring3,
            _ => panic!("invalid privilege level"),
        }
    }
}
