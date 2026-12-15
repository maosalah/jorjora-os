//! Per-CPU GDT, TSS and kernel per-CPU control block (KPCB).
//!
//! Each logical CPU owns its own GDT (so it can hold its own TSS descriptor), its
//! own TSS (so it has a private privilege-0 stack `RSP0` and a private IST
//! double-fault stack), and a KPCB reachable through the GS base. Sharing a single
//! TSS across CPUs is unsafe: two CPUs taking interrupts would use the same kernel
//! stack and corrupt each other. (R1-M2.)
//!
//! Every per-CPU kernel stack — the privilege-0 stack (`RSP0`, also the stack
//! all kernel work runs on after the first dispatch), the IST stacks for #DF,
//! NMI and #MC, and an AP's boot stack — sits directly above an **unmapped
//! guard page** ([`install_stack_guards`]). An overflow therefore faults
//! immediately instead of silently corrupting the TSS/GDT or a neighbouring
//! stack; the resulting #DF runs on its own IST stack and names the stack that
//! overflowed ([`guard_page_owner`]).

use core::sync::atomic::{AtomicU16, Ordering};
use x86_64::VirtAddr;
use x86_64::structures::gdt::{Descriptor, GlobalDescriptorTable, SegmentSelector};
use x86_64::structures::tss::TaskStateSegment;

/// IST slot used for the double-fault handler (per-CPU TSS).
pub const DOUBLE_FAULT_IST_INDEX: u16 = 0;
/// IST slot for the NMI handler (an NMI can arrive on any stack, even mid
/// stack switch).
pub const NMI_IST_INDEX: u16 = 1;
/// IST slot for the machine-check handler.
pub const MACHINE_CHECK_IST_INDEX: u16 = 2;

/// Max CPUs we keep per-CPU GDT/TSS/stacks for (matches smp::MAX_CPUS budget).
pub const MAX_CPUS: usize = 8;

const PAGE: usize = 4096;
const RSP0_STACK_SIZE: usize = PAGE * 8; // privilege-0 (ring3→ring0) stack
const DF_STACK_SIZE: usize = PAGE * 4;   // double-fault IST stack
const NMI_STACK_SIZE: usize = PAGE * 2;  // NMI IST stack
const MC_STACK_SIZE: usize = PAGE * 2;   // machine-check IST stack
/// AP boot stack (what `ap_main` and the AP idle loop run on before the AP's
/// first dispatch moves it onto RSP0).
pub const AP_BOOT_STACK_SIZE: usize = PAGE * 4;

/// One CPU's kernel stacks, each preceded (below) by a guard page that
/// `install_stack_guards` unmaps. Page-aligned so every guard is a whole page.
#[repr(C, align(4096))]
struct CpuStacks {
    guard_rsp0: [u8; PAGE],
    rsp0: [u8; RSP0_STACK_SIZE],
    guard_df: [u8; PAGE],
    df: [u8; DF_STACK_SIZE],
    guard_nmi: [u8; PAGE],
    nmi: [u8; NMI_STACK_SIZE],
    guard_mc: [u8; PAGE],
    mc: [u8; MC_STACK_SIZE],
    guard_boot: [u8; PAGE],
    boot: [u8; AP_BOOT_STACK_SIZE],
}

static mut STACKS: [CpuStacks; MAX_CPUS] = [const {
    CpuStacks {
        guard_rsp0: [0; PAGE],
        rsp0: [0; RSP0_STACK_SIZE],
        guard_df: [0; PAGE],
        df: [0; DF_STACK_SIZE],
        guard_nmi: [0; PAGE],
        nmi: [0; NMI_STACK_SIZE],
        guard_mc: [0; PAGE],
        mc: [0; MC_STACK_SIZE],
        guard_boot: [0; PAGE],
        boot: [0; AP_BOOT_STACK_SIZE],
    }
}; MAX_CPUS];

static GUARDS_INSTALLED: core::sync::atomic::AtomicBool = core::sync::atomic::AtomicBool::new(false);

/// (guard page address, stack name) for every guard of `cpu`.
fn guards_of(cpu: usize) -> [(u64, &'static str); 5] {
    unsafe {
        let st = &raw const STACKS[cpu];
        [
            ((&raw const (*st).guard_rsp0) as u64, "RSP0/kernel"),
            ((&raw const (*st).guard_df) as u64, "#DF IST"),
            ((&raw const (*st).guard_nmi) as u64, "NMI IST"),
            ((&raw const (*st).guard_mc) as u64, "#MC IST"),
            ((&raw const (*st).guard_boot) as u64, "AP boot"),
        ]
    }
}

#[inline]
fn top_of(base: u64, size: usize) -> u64 {
    (base + size as u64) & !0xF
}

/// Top of `cpu`'s AP boot stack (used by `smp::start_ap`).
pub fn ap_boot_stack_top(cpu: u32) -> u64 {
    let cpu = (cpu as usize).min(MAX_CPUS - 1);
    unsafe { top_of((&raw const STACKS[cpu].boot) as u64, AP_BOOT_STACK_SIZE) }
}

/// Unmap the guard page below every per-CPU kernel stack (all `MAX_CPUS` slots)
/// in the kernel page table. Must run on the BSP after the memory manager is
/// installed and BEFORE any user address space is created (process page
/// tables share the kernel's low-half tables, so the holes appear there too)
/// and before the APs start.
pub fn install_stack_guards() {
    use x86_64::structures::paging::{Mapper, Page, Size4KiB};
    if GUARDS_INSTALLED.load(Ordering::SeqCst) {
        return;
    }
    let mut ok = 0usize;
    let mut failed = 0usize;
    for cpu in 0..MAX_CPUS {
        for (addr, _) in guards_of(cpu) {
            let page = Page::<Size4KiB>::containing_address(VirtAddr::new(addr));
            let r = crate::kernel::memory::with_runtime_mapper(|mapper, _alloc| {
                match mapper.unmap(page) {
                    Ok((_frame, flush)) => {
                        flush.flush();
                        Ok(())
                    }
                    Err(_) => Err(crate::kernel::memory::MapError::MappingFailed),
                }
            });
            if r.is_ok() { ok += 1 } else { failed += 1 }
        }
    }
    GUARDS_INSTALLED.store(ok > 0, Ordering::SeqCst);
    crate::serial_println!(
        "[gdt] kernel stack guard pages: {} unmapped, {} failed ({} CPUs x RSP0/#DF/NMI/#MC/boot)",
        ok, failed, MAX_CPUS
    );
}

/// If `addr` lies in one of the per-CPU stack guard pages: `(cpu, stack name)`.
pub fn guard_page_owner(addr: u64) -> Option<(usize, &'static str)> {
    for cpu in 0..MAX_CPUS {
        for (g, name) in guards_of(cpu) {
            if addr >= g && addr < g + PAGE as u64 {
                return Some((cpu, name));
            }
        }
    }
    None
}

/// Kernel per-CPU control block, reachable via the GS base. `self_ptr` at offset 0
/// lets code load the KPCB address with a single `mov reg, gs:[0]`.
#[repr(C)]
#[derive(Clone, Copy)]
pub struct Kpcb {
    pub self_ptr: u64,         // offset 0: &Kpcb (GS self-reference)
    pub cpu_id: u32,           // offset 8: logical CPU index (0 = BSP)
    pub lapic_id: u32,         // offset 12
    pub kernel_rsp0: u64,      // offset 16: this CPU's privilege-0 stack top
    pub user_rsp_scratch: u64, // offset 24: SYSCALL entry stashes user RSP here
}

#[repr(C, align(16))]
struct PerCpu {
    kpcb: Kpcb,
    tss: TaskStateSegment,
    gdt: GlobalDescriptorTable,
}

impl PerCpu {
    const fn new() -> Self {
        PerCpu {
            kpcb: Kpcb { self_ptr: 0, cpu_id: 0, lapic_id: 0, kernel_rsp0: 0, user_rsp_scratch: 0 },
            tss: TaskStateSegment::new(),
            gdt: GlobalDescriptorTable::new(),
        }
    }
}

// One PerCpu per logical CPU, in .bss (low-mapped, reachable by APs on the kernel
// page table). Its stacks live in `STACKS` (guard-paged).
static mut PERCPU: [PerCpu; MAX_CPUS] = [const { PerCpu::new() }; MAX_CPUS];

// User selectors are identical across every per-CPU GDT (same layout), so they are
// published once from CPU 0 and read back as plain constants.
static USER_CODE_SEL: AtomicU16 = AtomicU16::new(0);
static USER_DATA_SEL: AtomicU16 = AtomicU16::new(0);

const IA32_GS_BASE: u32 = 0xC000_0101;
const IA32_KERNEL_GS_BASE: u32 = 0xC000_0102;
const IA32_EFER: u32 = 0xC000_0080;
const IA32_STAR: u32 = 0xC000_0081;
const IA32_LSTAR: u32 = 0xC000_0082;
const IA32_FMASK: u32 = 0xC000_0084;

extern "C" {
    fn syscall_instruction_stub();
}

#[inline]
unsafe fn wrmsr(msr: u32, val: u64) {
    let lo = val as u32;
    let hi = (val >> 32) as u32;
    core::arch::asm!("wrmsr", in("ecx") msr, in("eax") lo, in("edx") hi, options(nomem, nostack));
}

#[inline]
unsafe fn rdmsr(msr: u32) -> u64 {
    let lo: u32;
    let hi: u32;
    core::arch::asm!("rdmsr", in("ecx") msr, out("eax") lo, out("edx") hi, options(nomem, nostack));
    ((hi as u64) << 32) | lo as u64
}

/// Enable the `SYSCALL`/`SYSRET` fast system-call path on THIS CPU (R1-M6).
/// Requires the GDT order kernel-code(0x08), kernel-data(0x10), user-data(0x18),
/// user-code(0x20) — which `init_cpu` builds — so STAR's selector bases line up.
unsafe fn enable_syscall_msrs() {
    // EFER.SCE = 1 (enable SYSCALL/SYSRET).
    wrmsr(IA32_EFER, rdmsr(IA32_EFER) | 1);
    // STAR: [47:32]=kernel CS base (0x08) for SYSCALL; [63:48]=0x10 so SYSRET loads
    // user SS=0x10+8=0x18(|3) and user CS=0x10+16=0x20(|3).
    wrmsr(IA32_STAR, (0x10u64 << 48) | (0x08u64 << 32));
    // LSTAR: 64-bit SYSCALL entry point.
    wrmsr(IA32_LSTAR, syscall_instruction_stub as *const () as u64);
    // FMASK: clear TF (no single-stepping the kernel entry path on a user's
    // trap flag), IF (no nested IRQ during entry) and DF on syscall entry.
    wrmsr(IA32_FMASK, 0x700);
}

/// Set up THIS CPU's GDT + TSS + GS-base/KPCB and load them. Must run on the CPU
/// being initialised, exactly once. `cpu_id` is the logical index (0 = BSP).
pub fn init_cpu(cpu_id: u32, lapic_id: u32) {
    assert!((cpu_id as usize) < MAX_CPUS, "cpu_id out of range");
    use x86_64::instructions::segmentation::{Segment, CS, DS, SS};
    use x86_64::instructions::tables::load_tss;

    unsafe {
        let pc = &raw mut PERCPU[cpu_id as usize];

        // Per-CPU privilege-0 and IST stacks (16-byte aligned tops), each above
        // a guard page.
        let st = &raw const STACKS[cpu_id as usize];
        let rsp0_top = top_of((&raw const (*st).rsp0) as u64, RSP0_STACK_SIZE);
        let df_top = top_of((&raw const (*st).df) as u64, DF_STACK_SIZE);
        let nmi_top = top_of((&raw const (*st).nmi) as u64, NMI_STACK_SIZE);
        let mc_top = top_of((&raw const (*st).mc) as u64, MC_STACK_SIZE);
        (*pc).tss.privilege_stack_table[0] = VirtAddr::new(rsp0_top);
        (*pc).tss.interrupt_stack_table[DOUBLE_FAULT_IST_INDEX as usize] = VirtAddr::new(df_top);
        (*pc).tss.interrupt_stack_table[NMI_IST_INDEX as usize] = VirtAddr::new(nmi_top);
        (*pc).tss.interrupt_stack_table[MACHINE_CHECK_IST_INDEX as usize] = VirtAddr::new(mc_top);

        // Build the GDT. A 'static ref to this CPU's TSS is sound: PERCPU is static
        // so the TSS never moves.
        let tss_ref: &'static TaskStateSegment = &*(&raw const (*pc).tss);
        (*pc).gdt = GlobalDescriptorTable::new();
        let code = (*pc).gdt.add_entry(Descriptor::kernel_code_segment());
        let data = (*pc).gdt.add_entry(Descriptor::kernel_data_segment());
        let udata = (*pc).gdt.add_entry(Descriptor::user_data_segment());
        let ucode = (*pc).gdt.add_entry(Descriptor::user_code_segment());
        let tss_sel = (*pc).gdt.add_entry(Descriptor::tss_segment(tss_ref));

        // Publish KPCB (self-referential) and the user selectors (once).
        let kpcb_addr = (&raw const (*pc).kpcb) as u64;
        (*pc).kpcb = Kpcb { self_ptr: kpcb_addr, cpu_id, lapic_id, kernel_rsp0: rsp0_top, user_rsp_scratch: 0 };
        if cpu_id == 0 {
            USER_CODE_SEL.store(ucode.0, Ordering::SeqCst);
            USER_DATA_SEL.store(udata.0, Ordering::SeqCst);
        }

        // Load GDT (needs 'static), reload segments, load this CPU's TSS.
        let gdt_ref: &'static GlobalDescriptorTable = &*(&raw const (*pc).gdt);
        gdt_ref.load();
        CS::set_reg(code);
        DS::set_reg(data);
        SS::set_reg(data);
        load_tss(tss_sel);

        // GS base → KPCB. KERNEL_GS_BASE also = KPCB: the SYSCALL entry's swapgs
        // swaps GS_BASE↔KERNEL_GS_BASE, and since user code can only change GS_BASE
        // (not the privileged KERNEL_GS_BASE), swapgs always yields GS_BASE=KPCB on
        // kernel entry regardless of what ring 3 did to its GS.
        wrmsr(IA32_GS_BASE, kpcb_addr);
        wrmsr(IA32_KERNEL_GS_BASE, kpcb_addr);

        // Enable the SYSCALL/SYSRET fast path on this CPU (R1-M6).
        enable_syscall_msrs();
    }
}

/// تهيئة GDT — BSP (CPU 0). Kept as `init` for the existing boot call site.
pub fn init() {
    init_cpu(0, 0);
}

/// Per-CPU init for an Application Processor (called from `smp::ap_main`).
pub fn init_ap(cpu_id: u32, lapic_id: u32) {
    init_cpu(cpu_id, lapic_id);
}

pub fn user_code_selector() -> SegmentSelector {
    SegmentSelector(USER_CODE_SEL.load(Ordering::Relaxed))
}

pub fn user_data_selector() -> SegmentSelector {
    SegmentSelector(USER_DATA_SEL.load(Ordering::Relaxed))
}

/// This CPU's KPCB, via the GS-base self-pointer. Valid only after `init_cpu` has
/// run on this CPU (GS base set).
#[inline]
pub fn this_cpu() -> &'static Kpcb {
    let p: u64;
    unsafe {
        core::arch::asm!("mov {}, gs:[0]", out(reg) p, options(nomem, nostack, preserves_flags));
        &*(p as *const Kpcb)
    }
}

/// Top of THIS CPU's privilege-0 kernel stack (TSS.RSP0). Used by the usermode
/// entry trampoline to reset the kernel stack before `iretq`.
///
/// Resolved by APIC id rather than the GS base: this runs in the dispatch-to-user
/// path, and until `swapgs` lands (R1-M6) ring-3 code could have clobbered the GS
/// base, so a GS-relative read would be unsafe. Falls back to CPU 0 (the only CPU
/// that dispatches user code today).
pub fn kernel_stack_top() -> u64 {
    let apic = crate::kernel::apic::local_apic_id();
    unsafe {
        for i in 0..MAX_CPUS {
            let pc = &raw const PERCPU[i];
            if (*pc).kpcb.self_ptr != 0 && (*pc).kpcb.lapic_id == apic {
                return (*pc).kpcb.kernel_rsp0;
            }
        }
        ((&raw const PERCPU[0].kpcb.kernel_rsp0) as *const u64).read()
    }
}

/// Re-establish GS_BASE = KERNEL_GS_BASE = this CPU's KPCB before entering Ring 3
/// by any path other than the SYSCALL stub's own `swapgs; sysretq`.
///
/// The SYSCALL entry `swapgs` only yields the KPCB if KERNEL_GS_BASE holds it.
/// Ring 3 can change its GS base (`mov gs, <user selector>` loads base 0), and the
/// entry swapgs then parks that value in KERNEL_GS_BASE for the duration of the
/// syscall. A syscall that leaves through `enter_task` (exit, a reschedule that
/// dispatches another task) used to skip the second swapgs, so the next
/// `syscall` on this CPU swapped in base 0 and wrote `gs:[24]` with RSP still
/// on the user stack: a kernel fault on a user-controlled stack.
/// Resolved by APIC id (not GS) for the same reason as [`kernel_stack_top`].
pub fn reset_gs_bases() {
    let apic = crate::kernel::apic::local_apic_id();
    unsafe {
        let mut kpcb = (*(&raw const PERCPU[0])).kpcb.self_ptr;
        for i in 0..MAX_CPUS {
            let pc = &raw const PERCPU[i];
            if (*pc).kpcb.self_ptr != 0 && (*pc).kpcb.lapic_id == apic {
                kpcb = (*pc).kpcb.self_ptr;
                break;
            }
        }
        if kpcb != 0 {
            wrmsr(IA32_GS_BASE, kpcb);
            wrmsr(IA32_KERNEL_GS_BASE, kpcb);
        }
    }
}

/// Refresh the calling CPU's recorded APIC id in its KPCB (the id isn't known when
/// the BSP runs `init()` before the local APIC is enabled).
pub fn refresh_lapic_id() {
    let apic = crate::kernel::apic::local_apic_id();
    unsafe {
        // Match by current kernel_rsp0 is overkill; the BSP is always index 0 here.
        let pc = &raw mut PERCPU[0];
        if (*pc).kpcb.self_ptr != 0 {
            (*pc).kpcb.lapic_id = apic;
        }
    }
}
