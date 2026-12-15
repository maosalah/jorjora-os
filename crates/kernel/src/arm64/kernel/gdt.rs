//! aarch64 counterpart of `kernel::gdt` (mounted at that path by
//! `kernel/mod.rs`). There are no segments, TSS or IST on aarch64: what the
//! rest of the kernel needs from this module is the per-CPU kernel stack that
//! traps from EL0 land on (SP_EL1, set by `usermode::resume_task` before each
//! `eret` — the TSS.rsp0 equivalent) and placeholder Ring-3 selectors, which
//! the scheduler only checks for "is a user context" (non-zero).

pub const DOUBLE_FAULT_IST_INDEX: u16 = 0;
pub const NMI_IST_INDEX: u16 = 1;
pub const MACHINE_CHECK_IST_INDEX: u16 = 2;

pub const MAX_CPUS: usize = 8;

const PAGE: usize = 4096;
pub const AP_BOOT_STACK_SIZE: usize = PAGE * 4;

/// EL1 stack per CPU for exceptions taken from EL0 (and the code they run:
/// syscalls, the scheduler, page-fault resolution).
const KSTACK_SIZE: usize = 128 * 1024;

#[repr(C, align(16))]
struct KStacks([[u8; KSTACK_SIZE]; MAX_CPUS]);

static mut KSTACKS: KStacks = KStacks([[0; KSTACK_SIZE]; MAX_CPUS]);

/// x86 segment selector stand-in.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SegmentSelector(pub u16);

pub fn ap_boot_stack_top(_cpu: u32) -> u64 {
    0
}

pub fn install_stack_guards() {}

pub fn guard_page_owner(_addr: u64) -> Option<(usize, &'static str)> {
    None
}

pub fn init_cpu(_cpu_id: u32, _lapic_id: u32) {}

pub fn init() {}

pub fn init_ap(_cpu_id: u32, _lapic_id: u32) {}

pub fn user_code_selector() -> SegmentSelector {
    SegmentSelector(0x23)
}

pub fn user_data_selector() -> SegmentSelector {
    SegmentSelector(0x1b)
}

/// Top of this CPU's EL0-trap stack.
pub fn kernel_stack_top() -> u64 {
    let cpu = crate::kernel::smp::cpu_index().min(MAX_CPUS - 1);
    unsafe { (core::ptr::addr_of!(KSTACKS.0[cpu]) as u64) + KSTACK_SIZE as u64 }
}

pub fn refresh_lapic_id() {}

pub fn reset_gs_bases() {}
