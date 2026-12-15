//! x86_64: recreate `bootloader` 0.9's kernel environment (see its
//! `main.rs`/`page_table.rs`) and jump to the kernel.
//!
//! - The kernel ELF file stays where it was read (a `Kernel` region, like
//!   bootloader's copy at 0x400000, so `klog::ksyms` finds `.symtab`); each
//!   PT_LOAD segment is mapped page by page onto the file's frames at its
//!   `p_vaddr` (NX unless executable, writable if `W`). A `.bss` tail that
//!   shares a page with file data gets a copied frame, further `.bss` pages
//!   fresh zeroed frames.
//! - Level-4 entries are handed out exactly as bootloader does with no
//!   `[package.metadata.bootloader]`: entry 0 and the kernel's are taken,
//!   the next free one would be the (later removed) recursive entry, then the
//!   BootInfo page (`0x0000_0100_0000_0000` for a low kernel), the kernel
//!   stack right after it (one guard page, 512 pages), then the
//!   physical-memory window (2 MiB pages over `0..max_phys`).
//! - Then CR3 switch, a bootloader-like GDT (code 0x08, data 0x10), NXE and
//!   CR0.WP, `rsp` = stack top, `call _start` with `rdi = &BootInfo`,
//!   `rsi = HANDOFF_MAGIC`, `rdx = &Handoff` (virtual, in the window).

use core::arch::{asm, global_asm};

use uefi::boot::{self, AllocateType};

use crate::elf::{Elf, PF_W, PF_X};
use crate::memmap::{MT_BOOTINFO, MT_KERNEL, MT_LOADER, MT_PAGETABLE, MT_STACK};

const PRESENT: u64 = 1;
const WRITABLE: u64 = 2;
const HUGE: u64 = 1 << 7;
const NX: u64 = 1 << 63;
const ADDR_MASK: u64 = 0x000f_ffff_ffff_f000;

const STACK_PAGES: u64 = 512; // bootloader's default kernel-stack-size
const L4_SPAN: u64 = 1 << 39;

pub struct Prepared {
    pub cr3: u64,
    pub entry: u64,
    pub stack_top: u64,
    pub bootinfo_phys: u64,
    pub bootinfo_virt: u64,
    pub phys_offset: u64,
    /// MT_LOADER page: GDT at +0, GDTR at +0x40, trampoline code at +0x100.
    pub low_page: u64,
    pub tls: Option<bootloader::bootinfo::TlsTemplate>,
}

struct Tables {
    pool: u64,
    used: u64,
    cap: u64,
    root: u64,
}

impl Tables {
    fn alloc(&mut self) -> Result<u64, &'static str> {
        if self.used == self.cap {
            return Err("page-table pool exhausted");
        }
        let pa = self.pool + self.used * 4096;
        self.used += 1;
        unsafe { core::ptr::write_bytes(pa as *mut u8, 0, 4096) };
        Ok(pa)
    }

    /// Walk to the table at `level` (3 = PDPT, 2 = PD, 1 = PT) for `va`.
    fn table_for(&mut self, va: u64, level: u32) -> Result<*mut u64, &'static str> {
        let mut table = self.root as *mut u64;
        let mut lvl = 4;
        while lvl > level {
            let idx = ((va >> (12 + 9 * (lvl - 1))) & 0x1ff) as usize;
            let e = unsafe { table.add(idx) };
            let cur = unsafe { *e };
            if cur & PRESENT == 0 {
                let t = self.alloc()?;
                unsafe { *e = t | PRESENT | WRITABLE };
            } else if cur & HUGE != 0 {
                return Err("mapping collides with a huge page");
            }
            table = (unsafe { *e } & ADDR_MASK) as *mut u64;
            lvl -= 1;
        }
        Ok(table)
    }

    fn map_4k(&mut self, va: u64, pa: u64, flags: u64) -> Result<(), &'static str> {
        let pt = self.table_for(va, 1)?;
        let idx = ((va >> 12) & 0x1ff) as usize;
        unsafe { *pt.add(idx) = (pa & ADDR_MASK) | flags | PRESENT };
        Ok(())
    }

    fn map_2m(&mut self, va: u64, pa: u64, flags: u64) -> Result<(), &'static str> {
        let pd = self.table_for(va, 2)?;
        let idx = ((va >> 21) & 0x1ff) as usize;
        unsafe { *pd.add(idx) = (pa & ADDR_MASK) | flags | PRESENT | HUGE };
        Ok(())
    }

    /// Physical frame behind `va` (4 KiB mappings only).
    fn lookup(&self, va: u64) -> Option<u64> {
        let mut table = self.root as *const u64;
        for lvl in (1..=4).rev() {
            let idx = ((va >> (12 + 9 * (lvl - 1))) & 0x1ff) as usize;
            let e = unsafe { *table.add(idx) };
            if e & PRESENT == 0 {
                return None;
            }
            if lvl == 1 {
                return Some(e & ADDR_MASK);
            }
            table = (e & ADDR_MASK) as *const u64;
        }
        None
    }
}

fn alloc_pages(ty: boot::MemoryType, pages: u64) -> Result<u64, &'static str> {
    boot::allocate_pages(AllocateType::AnyPages, ty, pages as usize)
        .map(|p| p.as_ptr() as u64)
        .map_err(|_| "out of memory")
}

/// `bootloader`'s `UsedLevel4Entries::get_free_entries`.
fn take_l4(used: &mut [bool; 512], n: usize) -> Result<u64, &'static str> {
    let idx = (0..=512 - n).find(|&i| used[i..i + n].iter().all(|u| !u)).ok_or("no free level-4 entries")?;
    for u in &mut used[idx..idx + n] {
        *u = true;
    }
    Ok(idx as u64)
}

/// Build the kernel's address space while boot services still run.
/// `file` is the kernel ELF, already in MT_KERNEL pages.
pub fn prepare(file: &[u8], max_phys: u64) -> Result<Prepared, &'static str> {
    let elf = Elf::parse(file)?;
    let file_phys = file.as_ptr() as u64;
    if file_phys & 0xfff != 0 {
        return Err("kernel file buffer not page aligned");
    }

    let mut used = [false; 512];
    used[0] = true;
    let mut kspan = 0u64;
    for ph in elf.loads() {
        let s = ph.vaddr >> 39;
        let e = (ph.vaddr + ph.memsz) >> 39;
        for i in s..=e.min(511) {
            used[i as usize] = true;
        }
        if ph.vaddr >= 1 << 47 {
            return Err("higher-half kernels are not supported (bootloader 0.9 layout)");
        }
        kspan += ph.memsz + 4 * 1024 * 1024;
        if ph.offset & 0xfff != ph.vaddr & 0xfff {
            return Err("segment offset/vaddr not congruent mod 4 KiB");
        }
    }
    let _recursive = take_l4(&mut used, 1)?;
    let bootinfo_l4 = take_l4(&mut used, 1)?;
    let bootinfo_virt = bootinfo_l4 * L4_SPAN;
    let stack_bottom = bootinfo_virt + 4096 + 4096; // BootInfo page, guard page
    let stack_top = stack_bottom + STACK_PAGES * 4096;
    // The window covers at least the 32-bit space (LAPIC/IOAPIC/BARs live
    // there; the E820 map bootloader sees reaches 4 GiB on QEMU).
    let max_phys = max_phys.max(1 << 32);
    let l4_count = (max_phys + L4_SPAN - 1) / L4_SPAN;
    let phys_offset = take_l4(&mut used, l4_count as usize)? * L4_SPAN;

    // Page-table pool: window (1 PDPT per 512 GiB + 1 PD per GiB) + kernel
    // (1 PT per 2 MiB) + slack.
    let gib = (max_phys + (1 << 30) - 1) >> 30;
    let cap = l4_count + gib + kspan / (2 << 20) + 32;
    let pool = alloc_pages(MT_PAGETABLE, cap)?;
    let mut t = Tables { pool, used: 0, cap, root: 0 };
    t.root = t.alloc()?;

    // Kernel segments (bootloader `map_segment`).
    for ph in elf.loads() {
        let mut flags = 0;
        if ph.flags & PF_X == 0 {
            flags |= NX;
        }
        if ph.flags & PF_W != 0 {
            flags |= WRITABLE;
        }
        let page0 = ph.vaddr & !0xfff;
        if ph.filesz > 0 {
            let frame0 = (file_phys + ph.offset) & !0xfff;
            let frame_end = (file_phys + ph.offset + ph.filesz - 1) & !0xfff;
            let mut f = frame0;
            while f <= frame_end {
                t.map_4k(page0 + (f - frame0), f, flags)?;
                f += 4096;
            }
        }
        if ph.memsz > ph.filesz {
            let zero_start = ph.vaddr + ph.filesz;
            let zero_end = ph.vaddr + ph.memsz;
            if zero_start & 0xfff != 0 && ph.filesz > 0 {
                // The last file page also holds .bss: give it its own copy.
                let last = zero_start & !0xfff;
                let old = t.lookup(last).ok_or("bss page not mapped")?;
                let new = alloc_pages(MT_KERNEL, 1)?;
                unsafe {
                    core::ptr::copy_nonoverlapping(old as *const u8, new as *mut u8, 4096);
                    let off = (zero_start & 0xfff) as usize;
                    let end = if zero_end - last < 4096 { (zero_end - last) as usize } else { 4096 };
                    core::ptr::write_bytes((new as *mut u8).add(off), 0, end - off);
                }
                t.map_4k(last, new, flags)?;
            }
            let first = (zero_start + 0xfff) & !0xfff;
            if zero_end > first {
                let pages = (zero_end - first + 0xfff) / 4096;
                let frames = alloc_pages(MT_KERNEL, pages)?;
                unsafe { core::ptr::write_bytes(frames as *mut u8, 0, (pages * 4096) as usize) };
                for i in 0..pages {
                    t.map_4k(first + i * 4096, frames + i * 4096, flags)?;
                }
            }
        }
    }

    // BootInfo page and the stack (PRESENT | WRITABLE, like bootloader).
    let bootinfo_phys = alloc_pages(MT_BOOTINFO, 1)?;
    unsafe { core::ptr::write_bytes(bootinfo_phys as *mut u8, 0, 4096) };
    t.map_4k(bootinfo_virt, bootinfo_phys, WRITABLE)?;
    let stack = alloc_pages(MT_STACK, STACK_PAGES)?;
    for i in 0..STACK_PAGES {
        t.map_4k(stack_bottom + i * 4096, stack + i * 4096, WRITABLE)?;
    }

    // Physical-memory window, 2 MiB pages.
    let mut pa = 0u64;
    while pa < max_phys {
        t.map_2m(phys_offset + pa, pa, WRITABLE)?;
        pa += 2 << 20;
    }

    // bootloader 0.9 leaves two identity mappings the kernel relies on: its
    // own low pages (0x1000..~0x20000, which covers the SMP trampoline at
    // 0x8000) and the VGA window 0xa0000..0xc0000 (the text console writes
    // 0xb8000 directly). Reserve the low pages too where the firmware lets us.
    let mut pa = 0x1000;
    while pa < 0x20000 {
        let _ = boot::allocate_pages(AllocateType::Address(pa), MT_LOADER, 1);
        t.map_4k(pa, pa, WRITABLE)?;
        pa += 4096;
    }
    let mut pa = 0xa0000;
    while pa < 0xc0000 {
        t.map_4k(pa, pa, WRITABLE)?;
        pa += 4096;
    }

    // GDT + trampoline page, identity-mapped so the CR3 switch can run from
    // it. Prefer low memory (like bootloader's own pages below 1 MiB).
    let low_page = boot::allocate_pages(AllocateType::MaxAddress(0x9_ffff), MT_LOADER, 1)
        .map(|p| p.as_ptr() as u64)
        .or_else(|_| alloc_pages(MT_LOADER, 1))?;
    for ph in elf.loads() {
        if low_page + 4096 > ph.vaddr && low_page < ph.vaddr + ph.memsz {
            return Err("trampoline page collides with the kernel's virtual range");
        }
    }
    unsafe {
        let p = low_page as *mut u64;
        core::ptr::write_bytes(p as *mut u8, 0, 4096);
        *p.add(1) = 0x00af_9a00_0000_ffff; // 0x08: 64-bit code
        *p.add(2) = 0x00cf_9200_0000_ffff; // 0x10: data
        let gdtr = (low_page + 0x40) as *mut u8;
        (gdtr as *mut u16).write_unaligned(3 * 8 - 1);
        (gdtr.add(2) as *mut u64).write_unaligned(phys_offset + low_page);
        let code = core::slice::from_raw_parts(
            core::ptr::addr_of!(mikro_tramp_start),
            core::ptr::addr_of!(mikro_tramp_end) as usize - core::ptr::addr_of!(mikro_tramp_start) as usize,
        );
        core::ptr::copy_nonoverlapping(code.as_ptr(), (low_page + 0x100) as *mut u8, code.len());
    }
    t.map_4k(low_page, low_page, 0)?;

    let tls = elf.phdrs().find(|p| p.p_type == 7).map(|p| bootloader::bootinfo::TlsTemplate {
        start_addr: p.vaddr,
        file_size: p.filesz,
        mem_size: p.memsz,
    });
    Ok(Prepared {
        tls,
        cr3: t.root,
        entry: elf.entry,
        stack_top,
        bootinfo_phys,
        bootinfo_virt,
        phys_offset,
        low_page,
    })
}

extern "C" {
    static mikro_tramp_start: u8;
    static mikro_tramp_end: u8;
}

// rdi/rsi/rdx: kernel arguments; rcx: CR3; r8: stack top; r9: entry;
// r10: GDTR (virtual, in the new address space). Copied to the identity-mapped
// low page and run there: position independent.
global_asm!(
    ".global mikro_tramp_start",
    ".global mikro_tramp_end",
    "mikro_tramp_start:",
    "mov cr3, rcx",
    "mov rsp, r8",
    "lgdt [r10]",
    "push 0x08",
    "lea rax, [rip + 2f]",
    "push rax",
    "retfq",
    "2:",
    "mov ax, 0x10",
    "mov ds, ax",
    "mov es, ax",
    "xor eax, eax",
    "mov ss, ax",
    "mov fs, ax",
    "mov gs, ax",
    "xor ebp, ebp",
    "call r9",
    "3:",
    "cli",
    "hlt",
    "jmp 3b",
    "mikro_tramp_end:",
);

/// After ExitBootServices: write the BootInfo and enter the kernel.
pub unsafe fn enter(p: &Prepared, bootinfo: bootloader::BootInfo, handoff_phys: u64) -> ! {
    unsafe {
        (p.bootinfo_phys as *mut bootloader::BootInfo).write(bootinfo);
        // NXE (EFER bit 11) before NX entries go live; CR0.WP like bootloader.
        asm!(
            "mov ecx, 0xc0000080",
            "rdmsr",
            "or eax, 1 << 11",
            "wrmsr",
            "mov rax, cr0",
            "or rax, 1 << 16",
            "mov cr0, rax",
            out("rax") _, out("rcx") _, out("rdx") _,
        );
        // 8259 masks as a PC BIOS (SeaBIOS) leaves them: timer, keyboard,
        // cascade, FDC / RTC, mouse, FPU, primary IDE unmasked. OVMF masks
        // every line at ExitBootServices, and the kernel's PIC init keeps
        // the masks it finds (it only adds IRQ14), so without this the PIT
        // tick never arrives.
        asm!("out 0x21, al", in("al") 0xb8u8);
        asm!("out 0xa1, al", in("al") 0x8eu8);
        // A null IDT: the kernel installs its own first thing.
        let idtr: [u8; 10] = [0; 10];
        asm!("lidt [{}]", in(reg) idtr.as_ptr());
        let tramp = p.low_page + 0x100;
        asm!(
            "jmp {t}",
            t = in(reg) tramp,
            in("rdi") p.bootinfo_virt,
            in("rsi") mikro_handoff::HANDOFF_MAGIC,
            in("rdx") handoff_phys + p.phys_offset,
            in("rcx") p.cr3,
            in("r8") p.stack_top,
            in("r9") p.entry,
            in("r10") p.phys_offset + p.low_page + 0x40,
            options(noreturn)
        );
    }
}

/// CR4.LA57: firmware running with 5-level paging (the kernel's
/// `x86_64` 0.14 page-table code is 4-level only).
pub fn la57_enabled() -> bool {
    let cr4: u64;
    unsafe { asm!("mov {}, cr4", out(reg) cr4) };
    cr4 & (1 << 12) != 0
}
