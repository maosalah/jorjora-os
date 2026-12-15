//! aarch64: load the kernel's PT_LOAD segments at their physical load
//! addresses (`p_paddr`; the kernel links at phys 0x4020_0000) with
//! AllocatePages(AllocateAddress), then — after ExitBootServices — clean
//! everything the kernel will read to the point of coherency, turn the MMU
//! and caches off and branch to the physical entry with `x0 = &Handoff`,
//! `x1 = HANDOFF_MAGIC`.

use core::arch::asm;

use uefi::boot::{self, AllocateType};
use uefi::mem::memory_map::MemoryMap;
use uefi::println;

use crate::elf::Elf;
use crate::memmap::MT_KERNEL;

pub struct Prepared {
    pub entry: u64,
    pub image_start: u64,
    pub image_end: u64,
}

pub fn prepare(file: &[u8]) -> Result<Prepared, &'static str> {
    let elf = Elf::parse(file)?;
    let lo = elf.loads().map(|p| p.paddr).min().ok_or("no PT_LOAD segments")? & !0xfff;
    let hi = elf.loads().map(|p| p.paddr + p.memsz).max().unwrap();
    let hi = (hi + 0xfff) & !0xfff;
    let pages = ((hi - lo) / 4096) as usize;
    if boot::allocate_pages(AllocateType::Address(lo), MT_KERNEL, pages).is_err() {
        println!("The kernel's load range {:#x}..{:#x} is not free; firmware map:", lo, hi);
        if let Ok(map) = boot::memory_map(boot::MemoryType::LOADER_DATA) {
            for d in map.entries() {
                let e = d.phys_start + d.page_count * 4096;
                if e > lo && d.phys_start < hi {
                    println!("  {:#x}..{:#x} {:?}", d.phys_start, e, d.ty);
                }
            }
        }
        return Err("kernel load address owned by the firmware");
    }
    unsafe { core::ptr::write_bytes(lo as *mut u8, 0, hi as usize - lo as usize) };
    for ph in elf.loads() {
        let src = &file[ph.offset as usize..(ph.offset + ph.filesz) as usize];
        unsafe { core::ptr::copy_nonoverlapping(src.as_ptr(), ph.paddr as *mut u8, src.len()) };
    }
    if elf.entry < lo || elf.entry >= hi {
        return Err("ELF entry point is not a physical address inside the image");
    }
    Ok(Prepared { entry: elf.entry, image_start: lo, image_end: hi })
}

fn dcache_line() -> u64 {
    let ctr: u64;
    unsafe { asm!("mrs {}, ctr_el0", out(reg) ctr) };
    4 << ((ctr >> 16) & 0xf)
}

/// Clean + invalidate `[start, end)` to the point of coherency.
pub fn clean_range(start: u64, end: u64) {
    let line = dcache_line();
    let mut a = start & !(line - 1);
    while a < end {
        unsafe { asm!("dc civac, {}", in(reg) a) };
        a += line;
    }
    unsafe { asm!("dsb sy") };
}

/// After ExitBootServices (ranges already cleaned): MMU + caches off at the
/// current EL (1 or 2), invalidate the I-cache, branch to the kernel. Runs
/// from the identity-mapped loader image and touches no memory.
pub unsafe fn enter(entry: u64, handoff_phys: u64) -> ! {
    unsafe {
        asm!(
            "msr daifset, #0xf",
            "mrs x3, CurrentEL",
            "lsr x3, x3, #2",
            "cmp x3, #2",
            "b.eq 2f",
            "mrs x4, sctlr_el1",
            "bic x4, x4, #1",
            "bic x4, x4, #(1 << 2)",
            "bic x4, x4, #(1 << 12)",
            "dsb sy",
            "msr sctlr_el1, x4",
            "isb",
            "b 3f",
            "2:",
            "mrs x4, sctlr_el2",
            "bic x4, x4, #1",
            "bic x4, x4, #(1 << 2)",
            "bic x4, x4, #(1 << 12)",
            "dsb sy",
            "msr sctlr_el2, x4",
            "isb",
            "3:",
            "ic iallu",
            "dsb sy",
            "isb",
            "br x2",
            in("x0") handoff_phys,
            in("x1") mikro_handoff::HANDOFF_MAGIC,
            in("x2") entry,
            options(noreturn)
        );
    }
}
