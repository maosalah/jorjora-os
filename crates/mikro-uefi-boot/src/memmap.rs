//! Firmware memory map → `mikro_handoff::MemRegion` list (and, on x86, the
//! `bootloader` 0.9 `MemoryMap` inside `BootInfo`).
//!
//! Everything the loader leaves behind for the kernel is allocated with an
//! OS-loader-defined UEFI memory type (0x8000_0000+), so the final memory map
//! returned by ExitBootServices already says what each range is.

use mikro_handoff::{MemKind, MemRegion};
use uefi::boot::MemoryType;
use uefi::mem::memory_map::{MemoryMap, MemoryMapOwned};

/// Kernel image: the ELF file (x86: mapped in place) / the loaded segments
/// (aarch64), plus .bss frames.
pub const MT_KERNEL: MemoryType = MemoryType::custom(0x8000_4d01);
/// x86: the kernel's boot stack.
pub const MT_STACK: MemoryType = MemoryType::custom(0x8000_4d02);
/// x86: the kernel's initial page tables.
pub const MT_PAGETABLE: MemoryType = MemoryType::custom(0x8000_4d03);
/// x86: the `bootloader::BootInfo` page.
pub const MT_BOOTINFO: MemoryType = MemoryType::custom(0x8000_4d04);
/// What the `Handoff` points into (memory map, DTB copy), the handoff
/// itself, and the x86 GDT/trampoline page.
pub const MT_LOADER: MemoryType = MemoryType::custom(0x8000_4d05);

pub fn kind_of(ty: MemoryType) -> MemKind {
    match ty {
        MemoryType::CONVENTIONAL
        | MemoryType::BOOT_SERVICES_CODE
        | MemoryType::BOOT_SERVICES_DATA
        | MemoryType::LOADER_CODE
        | MemoryType::LOADER_DATA => MemKind::Usable,
        MemoryType::ACPI_RECLAIM => MemKind::AcpiReclaim,
        MemoryType::ACPI_NON_VOLATILE => MemKind::AcpiNvs,
        MemoryType::MMIO | MemoryType::MMIO_PORT_SPACE => MemKind::Mmio,
        MemoryType::RUNTIME_SERVICES_CODE => MemKind::RuntimeCode,
        MemoryType::RUNTIME_SERVICES_DATA => MemKind::RuntimeData,
        MemoryType::UNUSABLE => MemKind::Unusable,
        MT_KERNEL | MT_STACK | MT_PAGETABLE | MT_BOOTINFO => MemKind::Kernel,
        MT_LOADER => MemKind::Loader,
        _ => MemKind::Reserved,
    }
}

/// One firmware descriptor, sorted copy.
#[derive(Clone, Copy)]
pub struct Raw {
    pub start: u64,
    pub end: u64,
    pub ty: u32,
}

pub const MAX_RAW: usize = 1024;
static mut RAW: [Raw; MAX_RAW] = [Raw { start: 0, end: 0, ty: 0 }; MAX_RAW];

/// Copy the (final) firmware map into a static, sorted by start. No heap:
/// this runs after ExitBootServices.
pub fn sorted_raw(map: &MemoryMapOwned) -> &'static [Raw] {
    let raw = unsafe { &mut *core::ptr::addr_of_mut!(RAW) };
    let mut n = 0;
    for d in map.entries() {
        if n == MAX_RAW || d.page_count == 0 {
            continue;
        }
        raw[n] = Raw { start: d.phys_start, end: d.phys_start + d.page_count * 4096, ty: d.ty.0 };
        n += 1;
    }
    let raw = &mut raw[..n];
    raw.sort_unstable_by_key(|r| r.start);
    raw
}

/// Build the handoff memory map into `out`: sorted, adjacent ranges of the
/// same kind merged. Returns the entry count.
pub fn build_handoff_map(raw: &[Raw], out: &mut [MemRegion]) -> usize {
    let mut n = 0usize;
    for r in raw {
        let kind = kind_of(MemoryType(r.ty));
        if n > 0 {
            let last = &mut out[n - 1];
            if last.kind == kind && last.start + last.len == r.start {
                last.len += r.end - r.start;
                continue;
            }
        }
        if n == out.len() {
            break;
        }
        out[n] = MemRegion { start: r.start, len: r.end - r.start, kind, _pad: 0 };
        n += 1;
    }
    n
}

/// Highest end address of any range the firmware reported.
#[cfg(target_arch = "x86_64")]
pub fn max_phys(map: &MemoryMapOwned) -> u64 {
    map.entries().map(|d| d.phys_start + d.page_count * 4096).max().unwrap_or(0)
}

#[cfg(target_arch = "x86_64")]
pub mod bootinfo {
    //! `bootloader` 0.9's memory map (at most 64 regions, frame-granular).
    use super::*;
    use bootloader::bootinfo::{FrameRange, MemoryMap as BiMap, MemoryRegion, MemoryRegionType as T};

    fn bi_type(ty: u32) -> T {
        match MemoryType(ty) {
            MemoryType::CONVENTIONAL
            | MemoryType::BOOT_SERVICES_CODE
            | MemoryType::BOOT_SERVICES_DATA
            | MemoryType::LOADER_CODE
            | MemoryType::LOADER_DATA => T::Usable,
            MemoryType::ACPI_RECLAIM => T::AcpiReclaimable,
            MemoryType::ACPI_NON_VOLATILE => T::AcpiNvs,
            MemoryType::UNUSABLE => T::BadMemory,
            MT_KERNEL => T::Kernel,
            MT_STACK => T::KernelStack,
            MT_PAGETABLE => T::PageTable,
            MT_BOOTINFO => T::BootInfo,
            MT_LOADER => T::Bootloader,
            _ => T::Reserved,
        }
    }

    /// Like bootloader 0.9: frame 0 is `FrameZero`, everything else typed
    /// from the firmware map, adjacent same-type ranges merged. If the
    /// 64-entry table overflows, MMIO ranges are dropped first (E820 would not
    /// list most of them either), then reserved ones.
    pub fn build(raw: &[Raw]) -> BiMap {
        let mut regions: [(u64, u64, T); 256] = [(0, 0, T::Empty); 256];
        let mut n = 0usize;
        for pass in 0..3 {
            n = 0;
            for r in raw {
                let is_mmio = matches!(MemoryType(r.ty), MemoryType::MMIO | MemoryType::MMIO_PORT_SPACE);
                let t = bi_type(r.ty);
                if (pass >= 1 && is_mmio) || (pass >= 2 && t == T::Reserved) {
                    continue;
                }
                let (mut s, e) = (r.start, r.end);
                if s == 0 && t == T::Usable {
                    regions[n] = (0, 4096, T::FrameZero);
                    n += 1;
                    s = 4096;
                    if s >= e {
                        continue;
                    }
                }
                if n > 0 && regions[n - 1].2 == t && regions[n - 1].1 == s {
                    regions[n - 1].1 = e;
                    continue;
                }
                if n == regions.len() {
                    break;
                }
                regions[n] = (s, e, t);
                n += 1;
            }
            if n <= 64 {
                break;
            }
        }
        let mut map = BiMap::new();
        for &(s, e, t) in &regions[..n.min(64)] {
            map.add_region(MemoryRegion { range: FrameRange::new(s, e), region_type: t });
        }
        map
    }
}
