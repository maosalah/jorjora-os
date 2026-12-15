//! MikroOS on aarch64 (QEMU `virt` and other device-tree platforms).
//!
//! This module is the architecture layer: boot (`boot.s`, `link.ld`), the
//! exception vectors, the device-tree reader (`fdt`) and the platform it
//! discovers (`platform`: UART, GIC, timer PPIs, PCIe windows, RTC, power
//! key, PSCI conduit, RAM), GICv2/GICv3 + generic timer, PCI device
//! interrupts (`msi`: MSI-X/MSI via GICv2m or the ITS, INTx), PL011, PL061
//! (power key), PSCI, PCI resource setup, and the aarch64 versions of the x86-only
//! kernel modules (`arm64/kernel/`, mounted at `kernel::{interrupts, gdt,
//! apic, ioapic, smp, fpu}`). Everything else — memory manager, scheduler,
//! processes, IPC, VFS/MikroFS, drivers, network stack, the shell — is the
//! shared kernel, reached through the `x86_64`/`bootloader` stand-in crates.
//! `kmain` builds the same `BootInfo` the x86 bootloader hands over and runs
//! the common boot sequence (`run_kernel` in main.rs). See
//! `docs/arm64-port.md`.

pub mod cpu;
pub mod exceptions;
pub mod fdt;
pub mod gic;
pub mod mmu;
pub mod msi;
pub mod pci;
pub mod pl061;
pub mod platform;
pub mod psci;
pub mod timer;
pub mod uart;

use core::fmt::Write;
use core::panic::PanicInfo;

use bootloader::bootinfo::{FrameRange, MemoryMap, MemoryRegion, MemoryRegionType};
use bootloader::BootInfo;

use platform::{Platform, Range};

core::arch::global_asm!(include_str!("boot.s"));
core::arch::global_asm!(include_str!("vectors.s"));

/// Kernel half of the address space: VA = KERNEL_VA_BASE + phys for all of
/// RAM, the device windows and the kernel image (link.ld). This is also the
/// `physical_memory_offset` the shared memory manager uses.
pub const KERNEL_VA_BASE: usize = 0xFFFF_8000_0000_0000;

pub const fn phys_to_virt(pa: usize) -> usize {
    pa + KERNEL_VA_BASE
}

pub const fn virt_to_phys(va: usize) -> usize {
    va - KERNEL_VA_BASE
}

extern "C" {
    static __kernel_start: u8;
    static __kernel_end: u8;
}

/// Boot-time console output that needs no heap or locks.
macro_rules! early {
    ($($arg:tt)*) => {{
        let _ = writeln!(crate::kernel::klog::RawSerial, $($arg)*);
    }};
}

static mut BOOT_INFO: Option<BootInfo> = None;

#[no_mangle]
extern "C" fn kmain(arg0: u64, arg1: u64) -> ! {
    exceptions::init();
    early!("[MikroOS/arm64] Booting (EL1, MMU + caches on)");

    // boot.s passes the entry x0/x1 through. The MikroOS UEFI loader sets
    // x1 = HANDOFF_MAGIC, x0 = &Handoff (physical); QEMU `-kernel` does not.
    // The handoff and what it points to may sit above the first GiB that
    // boot.s maps, so map those GiBs before touching them.
    use crate::kernel::handoff;
    if arg1 == mikro_handoff::HANDOFF_MAGIC {
        mmu::map_early_ram(arg0, core::mem::size_of::<mikro_handoff::Handoff>() as u64);
        unsafe { handoff::install(phys_to_virt(arg0 as usize) as *const mikro_handoff::Handoff, KERNEL_VA_BASE as u64) };
        if let Some(h) = handoff::get() {
            let bytes = h.memmap_len * core::mem::size_of::<mikro_handoff::MemRegion>() as u64;
            mmu::map_early_ram(h.memmap, bytes);
            if h.dtb != 0 {
                mmu::map_early_ram(h.dtb, 1 << 20);
            }
        }
    } else {
        unsafe { handoff::install(core::ptr::null(), KERNEL_VA_BASE as u64) };
        handoff::set_legacy_dtb(platform::QEMU_DTB_PHYS);
    }

    let info = discover_platform();
    crate::run_kernel(info)
}

/// The DTB (UEFI handoff, else the base of RAM) → `platform`, the linear
/// map, console, memory map, PCI windows and BARs, then the `BootInfo`.
fn discover_platform() -> &'static BootInfo {
    let dtb = crate::kernel::handoff::get()
        .map(|h| h.dtb)
        .filter(|&d| d != 0)
        .unwrap_or(platform::QEMU_DTB_PHYS);
    if !mmu::is_mapped(dtb) {
        mmu::map_early_ram(dtb, 16 << 20);
    }
    if !platform::discover(dtb) {
        early!("[MikroOS/arm64] no DTB at {:#x}: using the QEMU virt defaults", dtb);
    }
    let plat = platform::get();
    mmu::init(plat);
    uart::set_base(plat.uart);
    platform::print_summary();
    crate::kernel::bootcfg::set_platform_cmdline(plat.cmdline);

    let map = memory_map(plat);

    match &plat.pci {
        Some(h) => {
            x86_64::instructions::port::set_platform(
                if h.io.present() { phys_to_virt(h.io.cpu as usize) as u64 } else { 0 },
                phys_to_virt(h.ecam.base as usize) as u64,
                h.bus_end - h.bus_start + 1,
            );
            pci::assign_bars(plat, h);
        }
        None => x86_64::instructions::port::set_platform(0, 0, 0),
    }

    unsafe {
        BOOT_INFO = Some(BootInfo::new(map, None, 0, KERNEL_VA_BASE as u64));
        (*core::ptr::addr_of!(BOOT_INFO)).as_ref().unwrap()
    }
}

const PAGE: u64 = 0x1000;

/// The frame map: RAM (the UEFI memory map's free ranges when there is one,
/// else the DTB's memory banks) minus the kernel image, the DTB and every
/// reserved range.
fn memory_map(p: &Platform) -> MemoryMap {
    let kstart = virt_to_phys(unsafe { &__kernel_start as *const u8 as usize }) as u64 & !(PAGE - 1);
    let kend = (virt_to_phys(unsafe { &__kernel_end as *const u8 as usize }) as u64 + PAGE - 1) & !(PAGE - 1);

    // Holes, page-rounded outwards and sorted by base.
    let mut holes = [Range::default(); platform::MAX_RESERVED + 1];
    let mut nholes = 0;
    for r in core::iter::once(Range::new(kstart, kend - kstart)).chain(p.reserved().iter().copied()) {
        if r.is_empty() || nholes == holes.len() {
            continue;
        }
        let base = r.base & !(PAGE - 1);
        let end = (r.end() + PAGE - 1) & !(PAGE - 1);
        let mut i = nholes;
        while i > 0 && holes[i - 1].base > base {
            holes[i] = holes[i - 1];
            i -= 1;
        }
        holes[i] = Range::new(base, end - base);
        nholes += 1;
    }

    let mut map = MemoryMap::new();
    let mut usable = |r: Range| {
        let mut cur = (r.base + PAGE - 1) & !(PAGE - 1);
        let end = r.end() & !(PAGE - 1);
        for h in &holes[..nholes] {
            if h.end() <= cur || h.base >= end {
                continue;
            }
            if h.base > cur {
                map.add_region(MemoryRegion {
                    range: FrameRange::new(cur, h.base),
                    region_type: MemoryRegionType::Usable,
                });
            }
            cur = cur.max(h.end());
        }
        if cur < end {
            map.add_region(MemoryRegion { range: FrameRange::new(cur, end), region_type: MemoryRegionType::Usable });
        }
    };
    let fw = crate::kernel::handoff::memory_map();
    if fw.iter().any(|m| m.kind == mikro_handoff::MemKind::Usable) {
        for m in fw.iter().filter(|m| m.kind == mikro_handoff::MemKind::Usable) {
            usable(Range::new(m.start, m.len));
        }
    } else {
        for r in p.ram() {
            usable(*r);
        }
    }

    map.add_region(MemoryRegion { range: FrameRange::new(kstart, kend), region_type: MemoryRegionType::Kernel });
    for h in &holes[..nholes] {
        if h.base != kstart && p.ram().iter().any(|m| h.base < m.end() && m.base < h.end()) {
            map.add_region(MemoryRegion {
                range: FrameRange::new(h.base, h.end()),
                region_type: MemoryRegionType::Reserved,
            });
        }
    }
    let total: u64 = map
        .iter()
        .filter(|r| r.region_type == MemoryRegionType::Usable)
        .map(|r| r.range.end_addr() - r.range.start_addr())
        .sum();
    early!(
        "[MikroOS/arm64] image {:#x}..{:#x}; {} MiB usable in {} region(s)",
        kstart, kend, total >> 20,
        map.iter().filter(|r| r.region_type == MemoryRegionType::Usable).count()
    );
    map
}

#[panic_handler]
fn panic(info: &PanicInfo) -> ! {
    x86_64::instructions::interrupts::disable();
    early!("\n[MikroOS/arm64] KERNEL PANIC: {}", info);
    loop {
        cpu::wfi();
    }
}
