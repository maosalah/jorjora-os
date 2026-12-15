//! Translation tables.
//!
//! - TTBR1 (48-bit, kernel half): the linear map VA = `KERNEL_VA_BASE` +
//!   phys in 1 GiB blocks. boot.s builds L0\[256\] → `boot_l1_hi` (physical
//!   0..512 GiB) holding the first GiB (devices) and the GiB of the image;
//!   [`init`] adds every RAM bank and every discovered device window (GIC,
//!   UART, RTC, GPIO, PCIe ECAM, I/O and 32/64-bit memory windows), hanging
//!   more L1 tables off L0 for physical addresses above 512 GiB (QEMU
//!   `virt`'s 64-bit PCIe window is 512 GiB..1 TiB).
//! - TTBR0 (48-bit, 4 levels): exactly the x86-64 layout, so the shared
//!   memory manager (`kernel::memory`, through the `x86_64` shim's
//!   `OffsetPageTable`) owns it unchanged: the kernel heap and MMIO mappings
//!   it creates live here and are copied into every process's root, like the
//!   x86 kernel half of a PML4. [`init`] installs an empty root for it.

use core::arch::asm;

use super::platform::{Platform, Range};

const VALID: u64 = 1 << 0;
const TABLE: u64 = 3;
const ATTR_NORMAL: u64 = 1 << 2; // MAIR index 1 (Normal WB); index 0 = Device
const SH_INNER: u64 = 3 << 8;
const AF: u64 = 1 << 10;
const PXN: u64 = 1 << 53;
const UXN: u64 = 1 << 54;

const RAM_BLOCK: u64 = VALID | ATTR_NORMAL | SH_INNER | AF | UXN;
const DEV_BLOCK: u64 = VALID | AF | PXN | UXN;

pub const GIB: usize = 1 << 30;
const GIB64: u64 = GIB as u64;
/// Physical span of one L1 table.
const L1_SPAN: u64 = 512 * GIB64;
/// L0 slot of `KERNEL_VA_BASE` (0xFFFF_8000_0000_0000).
const L0_BASE: usize = 256;
/// L1 tables beyond `boot_l1_hi`: physical 512 GiB .. 2 TiB.
const EXTRA_L1: usize = 3;

#[repr(C, align(4096))]
pub struct Table(pub [u64; 512]);

extern "C" {
    static mut boot_l0_hi: Table;
    static mut boot_l1_hi: Table;
}

/// The kernel's TTBR0 root ("kernel PML4" for `kernel::memory`).
static mut KERNEL_L0: Table = Table([0; 512]);
static mut L1_POOL: [Table; EXTRA_L1] = [const { Table([0; 512]) }; EXTRA_L1];

fn kva_to_phys<T>(p: *const T) -> u64 {
    super::virt_to_phys(p as usize) as u64
}

/// The L1 table covering physical `pa`, hooked into L0 on first use; None
/// beyond the pool.
fn l1_for(pa: u64, create: bool) -> Option<&'static mut Table> {
    let idx = (pa / L1_SPAN) as usize;
    unsafe {
        let l0 = &mut *core::ptr::addr_of_mut!(boot_l0_hi);
        if idx == 0 {
            return Some(&mut *core::ptr::addr_of_mut!(boot_l1_hi));
        }
        if idx > EXTRA_L1 {
            return None;
        }
        let t = &mut (*core::ptr::addr_of_mut!(L1_POOL))[idx - 1];
        if l0.0[L0_BASE + idx] & VALID == 0 {
            if !create {
                return None;
            }
            l0.0[L0_BASE + idx] = kva_to_phys(t as *const Table) | TABLE;
        }
        Some(t)
    }
}

fn gibs(r: Range) -> core::ops::RangeInclusive<u64> {
    r.base / GIB64..=(r.end() - 1) / GIB64
}

/// Install `block` for every GiB of `r` whose slot is still empty. False if
/// part of `r` is beyond what the tables can map.
fn map_gibs(r: Range, block: u64) -> bool {
    let mut ok = true;
    for gib in gibs(r) {
        let pa = gib * GIB64;
        match l1_for(pa, true) {
            Some(l1) => {
                let e = &mut l1.0[((pa % L1_SPAN) / GIB64) as usize];
                if *e & VALID == 0 {
                    *e = block | pa;
                }
            }
            None => ok = false,
        }
    }
    ok
}

fn flush_tlb() {
    unsafe {
        asm!("dsb ishst", "tlbi vmalle1is", "dsb ish", "isb", options(nostack));
    }
}

/// Early: make RAM `[pa, pa+len)` (a DTB the UEFI loader put outside the
/// image's GiB) readable through the linear map before the platform is
/// known.
pub fn map_early_ram(pa: u64, len: u64) {
    map_gibs(Range::new(pa, len.max(1)), RAM_BLOCK);
    flush_tlb();
}

/// Map all RAM banks (Normal) and every device window (Device-nGnRE) of
/// `p` into the linear map, then switch TTBR0 to a 48-bit, 4-level empty
/// root (dropping the boot identity map).
pub fn init(p: &Platform) {
    for r in p.ram() {
        if !map_gibs(*r, RAM_BLOCK) {
            crate::serial_println!("[mmu] RAM {:#x}..{:#x} beyond the linear map; ignored", r.base, r.end());
        }
    }
    for r in p.device_ranges() {
        let dev = gibs(r);
        if p.ram().iter().any(|m| {
            let ram = gibs(*m);
            dev.start() <= ram.end() && ram.start() <= dev.end()
        }) {
            // A Device block there would make that RAM uncacheable (never
            // the case on `virt`); the RAM mapping wins.
            crate::serial_println!("[mmu] WARNING: device {:#x}..{:#x} shares a GiB with RAM", r.base, r.end());
            continue;
        }
        if !map_gibs(r, DEV_BLOCK) {
            crate::serial_println!("[mmu] device {:#x}..{:#x} beyond the linear map; unmapped", r.base, r.end());
        }
    }

    let root = kva_to_phys(core::ptr::addr_of!(KERNEL_L0));
    unsafe {
        let mut tcr: u64;
        asm!("mrs {}, tcr_el1", out(reg) tcr, options(nomem, nostack));
        tcr = (tcr & !0x3f) | 16; // T0SZ = 16: 48-bit, walk starts at L0
        asm!(
            "dsb ishst",
            "msr ttbr0_el1, {root}",
            "msr tcr_el1, {tcr}",
            "isb",
            "tlbi vmalle1is",
            "dsb ish",
            "isb",
            root = in(reg) root,
            tcr = in(reg) tcr,
            options(nostack)
        );
    }
}

/// Is physical `pa` reachable through the linear map?
pub fn is_mapped(pa: u64) -> bool {
    l1_for(pa, false).map_or(false, |l1| l1.0[((pa % L1_SPAN) / GIB64) as usize] & VALID != 0)
}
