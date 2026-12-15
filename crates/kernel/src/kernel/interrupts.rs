//! Interrupt Handling
//! 
//! CPU interrupt and exception handling

use core::arch::global_asm;
use x86_64::structures::idt::{InterruptDescriptorTable, InterruptStackFrame, PageFaultErrorCode};
use x86_64::{PrivilegeLevel, VirtAddr};
use lazy_static::lazy_static;
use pic8259::ChainedPics;
use spin::Mutex;
use core::sync::atomic::{AtomicU64, Ordering};
use crate::println;

global_asm!(
    r#"
    .global syscall_interrupt_stub
syscall_interrupt_stub:
    cld

    push r15
    push r14
    push r13
    push r12
    push r11
    push r10
    push r9
    push r8
    push rbp
    push rsi
    push rdi
    push rdx
    push rcx
    push rbx
    push rax

    mov rdi, rsp
    call syscall_interrupt_entry

    mov [rsp], rax

    pop rax
    pop rbx
    pop rcx
    pop rdx
    pop rdi
    pop rsi
    pop rbp
    pop r8
    pop r9
    pop r10
    pop r11
    pop r12
    pop r13
    pop r14
    pop r15

    iretq
    "#
);

extern "C" {
    fn syscall_interrupt_stub();
}

// Timer interrupt stub. Mirrors the syscall stub: it pushes all 15 GPRs so the
// Rust handler can snapshot (and, on a context switch, rewrite) the complete
// register state of the interrupted process. Unlike the syscall stub it does not
// write a return value back — the epilogue simply pops whatever the handler left
// in the frame and `iretq`s, which is either the same process (no switch) or the
// next process (preemptive switch).
global_asm!(
    r#"
    .global timer_interrupt_stub
timer_interrupt_stub:
    cld
    push r15
    push r14
    push r13
    push r12
    push r11
    push r10
    push r9
    push r8
    push rbp
    push rsi
    push rdi
    push rdx
    push rcx
    push rbx
    push rax

    mov rdi, rsp
    call timer_interrupt_entry

    pop rax
    pop rbx
    pop rcx
    pop rdx
    pop rdi
    pop rsi
    pop rbp
    pop r8
    pop r9
    pop r10
    pop r11
    pop r12
    pop r13
    pop r14
    pop r15

    iretq
    "#
);

extern "C" {
    fn timer_interrupt_stub();
}

// LAPIC-timer stub for Application Processors (R1-M4b). Identical to the PIT timer
// stub but calls `lapic_timer_entry`, which drives per-CPU scheduling on the AP:
// dispatching a ready process when the AP is idle and preempting it on later ticks.
global_asm!(
    r#"
    .global lapic_timer_stub
lapic_timer_stub:
    cld
    push r15
    push r14
    push r13
    push r12
    push r11
    push r10
    push r9
    push r8
    push rbp
    push rsi
    push rdi
    push rdx
    push rcx
    push rbx
    push rax

    mov rdi, rsp
    call lapic_timer_entry

    pop rax
    pop rbx
    pop rcx
    pop rdx
    pop rdi
    pop rsi
    pop rbp
    pop r8
    pop r9
    pop r10
    pop r11
    pop r12
    pop r13
    pop r14
    pop r15

    iretq
    "#
);

extern "C" {
    fn lapic_timer_stub();
}

// "Kick" stub (`apic::KICK_VECTOR`): the BSP's one-shot LAPIC timer for sub-tick
// deadlines and the reschedule IPI to an idle CPU. Full register save like the
// timer stubs, because an idle CPU dispatches a task straight from it.
global_asm!(
    r#"
    .global kick_stub
kick_stub:
    cld
    push r15
    push r14
    push r13
    push r12
    push r11
    push r10
    push r9
    push r8
    push rbp
    push rsi
    push rdi
    push rdx
    push rcx
    push rbx
    push rax

    mov rdi, rsp
    call kick_entry

    pop rax
    pop rbx
    pop rcx
    pop rdx
    pop rdi
    pop rsi
    pop rbp
    pop r8
    pop r9
    pop r10
    pop r11
    pop r12
    pop r13
    pop r14
    pop r15

    iretq
    "#
);

extern "C" {
    fn kick_stub();
}

// SYSCALL/SYSRET fast-path entry (R1-M6), targeted by IA32_LSTAR. On `syscall` the
// CPU put the user RIP in RCX and RFLAGS in R11, masked RFLAGS by FMASK (IF/DF
// cleared), loaded kernel CS/SS from STAR — but did NOT switch the stack. We:
//   1. swapgs → GS base = this CPU's KPCB.
//   2. stash user RSP in KPCB.user_rsp_scratch (gs:[24]); load the kernel stack
//      top from KPCB.kernel_rsp0 (gs:[16]).
//   3. build a full SyscallSavedRegisters frame so we can reuse the existing
//      `syscall_interrupt_entry` unchanged (RIP=RCX, RFLAGS=R11, user CS/SS = 0x23/
//      0x1b, user RSP from the scratch).
//   4. on return, reload the user context FROM THE FRAME (so a handler that rewinds
//      RIP for SYS_RETRY takes effect), restore user RSP, swapgs, sysretq.
global_asm!(
    r#"
    .global syscall_instruction_stub
syscall_instruction_stub:
    swapgs
    mov gs:[24], rsp                 # KPCB.user_rsp_scratch = user RSP
    mov rsp, gs:[16]                 # RSP = KPCB.kernel_rsp0 (kernel stack top)

    # Build SyscallSavedRegisters (high offset pushed first).
    push 0x1b                        # ss   (user data | RPL3)
    push qword ptr gs:[24]           # user_rsp (from scratch, no reg clobbered)
    push r11                         # rflags (user)
    push 0x23                        # cs   (user code | RPL3)
    push rcx                         # rip  (user)
    push r15
    push r14
    push r13
    push r12
    push r11
    push r10
    push r9
    push r8
    push rbp
    push rsi
    push rdi
    push rdx
    push rcx
    push rbx
    push rax

    mov rdi, rsp
    call syscall_interrupt_entry
    mov [rsp], rax                   # return value into the rax slot

    # SYSRET to a non-canonical RIP raises #GP in RING 0 but on the USER stack
    # (Intel; CVE-2012-0217), i.e. a user-controlled kernel stack. Never return
    # to an address above the user half: such a task is killed like any other
    # faulting one (an iretq there would #GP in ring 0 too, with the user GS).
    mov rcx, 0x00007FFFFFFFFFFF
    cmp [rsp + 120], rcx
    ja 2f

    # Reload user context from the frame (offsets per SyscallSavedRegisters).
    mov rax, [rsp + 0]
    mov rbx, [rsp + 8]
    mov rdx, [rsp + 24]
    mov rdi, [rsp + 32]
    mov rsi, [rsp + 40]
    mov rbp, [rsp + 48]
    mov r8,  [rsp + 56]
    mov r9,  [rsp + 64]
    mov r10, [rsp + 72]
    mov r12, [rsp + 88]
    mov r13, [rsp + 96]
    mov r14, [rsp + 104]
    mov r15, [rsp + 112]
    mov rcx, [rsp + 120]             # SYSRET RIP   (= frame.rip)
    mov r11, [rsp + 136]             # SYSRET RFLAGS (= frame.rflags)
    mov rsp, [rsp + 144]             # user RSP     (must be loaded last)
    swapgs
    sysretq

2:
    call syscall_noncanonical_return  # never returns
    "#
);
// `syscall_instruction_stub` is referenced from `gdt::enable_syscall_msrs` (LSTAR).

/// PIC 1 offset
pub const PIC_1_OFFSET: u8 = 32;
/// PIC 2 offset
pub const PIC_2_OFFSET: u8 = PIC_1_OFFSET + 8;

/// Timer frequency in Hz. The PIT is explicitly programmed to this rate in
/// `init` (the BIOS default is ~18.2 Hz). A finer tick = lower scheduling /
/// poll-loop latency, which is what keeps the GUI responsive — at 18 Hz every
/// `sleep(1)` cost 55 ms, so each keystroke/IPC hop stacked tens of ms.
pub const TIMER_FREQ_HZ: u64 = 100;

/// PIT base frequency (Hz). `divisor = PIT_BASE / TIMER_FREQ_HZ`.
const PIT_BASE_HZ: u32 = 1_193_182;

/// Program PIT channel 0 (square wave, mode 3) to fire at `TIMER_FREQ_HZ`.
fn program_pit() {
    use x86_64::instructions::port::Port;
    let divisor = (PIT_BASE_HZ / TIMER_FREQ_HZ as u32) as u16;
    let mut cmd: Port<u8> = Port::new(0x43);
    let mut data: Port<u8> = Port::new(0x40);
    unsafe {
        cmd.write(0x36u8); // ch0, lobyte/hibyte, mode 3
        data.write((divisor & 0xff) as u8);
        data.write((divisor >> 8) as u8);
    }
}

/// System tick counter (incremented on each timer interrupt)
pub static TICKS: AtomicU64 = AtomicU64::new(0);

/// Get the system uptime in seconds
pub fn uptime_seconds() -> u64 {
    TICKS.load(Ordering::Relaxed) / TIMER_FREQ_HZ
}

/// Milliseconds since boot (tick-resolution).
pub fn get_ms() -> u64 {
    TICKS.load(Ordering::Relaxed).saturating_mul(1000) / TIMER_FREQ_HZ
}

/// Convert a wall-clock duration in milliseconds to timer ticks (≥1), so
/// timeouts stay correct regardless of `TIMER_FREQ_HZ`.
pub fn ms_to_ticks(ms: u64) -> u64 {
    (ms.saturating_mul(TIMER_FREQ_HZ) / 1000).max(1)
}

/// Get the raw tick count
pub fn get_ticks() -> u64 {
    TICKS.load(Ordering::Relaxed)
}

/// Chained PICs
pub static PICS: Mutex<ChainedPics> = Mutex::new(unsafe {
    ChainedPics::new(PIC_1_OFFSET, PIC_2_OFFSET)
});

/// أرقام المقاطعات
#[derive(Debug, Clone, Copy)]
#[repr(u8)]
pub enum InterruptIndex {
    /// مؤقت
    Timer = PIC_1_OFFSET,
    /// لوحة المفاتيح
    Keyboard,
    /// RTL8139 NIC (IRQ 11, slave PIC) — R6 interrupt-driven RX.
    Network = PIC_1_OFFSET + 11,
    /// PS/2 mouse (IRQ 12, slave PIC)
    Mouse = PIC_1_OFFSET + 12,
    /// ATA Primary (IRQ 14)
    AtaPrimary = PIC_1_OFFSET + 14,
    /// ATA Secondary (IRQ 15)
    AtaSecondary = PIC_1_OFFSET + 15,
}

impl InterruptIndex {
    pub fn as_u8(self) -> u8 {
        self as u8
    }

    fn as_usize(self) -> usize {
        usize::from(self.as_u8())
    }
}

lazy_static! {
    /// جدول واصفات المقاطعات
    static ref IDT: InterruptDescriptorTable = {
        let mut idt = InterruptDescriptorTable::new();
        
        // استثناءات المعالج
        idt.breakpoint.set_handler_fn(breakpoint_handler);
        // #DF, NMI and #MC run on their own per-CPU IST stacks (each below an
        // unmapped guard page, see gdt.rs): they must work even when the
        // interrupted kernel stack is exhausted or corrupt.
        unsafe {
            idt.double_fault
                .set_handler_fn(double_fault_handler)
                .set_stack_index(super::gdt::DOUBLE_FAULT_IST_INDEX);
            idt.non_maskable_interrupt
                .set_handler_fn(nmi_handler)
                .set_stack_index(super::gdt::NMI_IST_INDEX);
            idt.machine_check
                .set_handler_fn(machine_check_handler)
                .set_stack_index(super::gdt::MACHINE_CHECK_IST_INDEX);
        }
        idt.page_fault.set_handler_fn(page_fault_handler);
        idt.general_protection_fault.set_handler_fn(general_protection_fault_handler);
        idt.invalid_opcode.set_handler_fn(invalid_opcode_handler);
        idt.divide_error.set_handler_fn(divide_error_handler);
        // Every remaining architectural exception gets a handler. An exception
        // with no handler escalates to #NP → #DF, so before this a Ring-3
        // program could panic the whole kernel (e.g. `popfq` with TF set → #DB,
        // or a non-canonical RSP → #SS).
        idt.debug.set_handler_fn(debug_handler);
        idt.overflow.set_handler_fn(overflow_handler);
        idt.bound_range_exceeded.set_handler_fn(bound_range_handler);
        idt.device_not_available.set_handler_fn(device_not_available_handler);
        idt.invalid_tss.set_handler_fn(invalid_tss_handler);
        idt.segment_not_present.set_handler_fn(segment_not_present_handler);
        idt.stack_segment_fault.set_handler_fn(stack_segment_fault_handler);
        idt.x87_floating_point.set_handler_fn(x87_fp_handler);
        idt.alignment_check.set_handler_fn(alignment_check_handler);
        idt.simd_floating_point.set_handler_fn(simd_fp_handler);
        idt.virtualization.set_handler_fn(virtualization_handler);
        
        // مقاطعات الأجهزة
        // Timer uses an assembly stub (like the syscall gate) so we can save and
        // restore ALL general-purpose registers — the prerequisite for true
        // preemptive context switching between Ring-3 processes.
        unsafe {
            idt[InterruptIndex::Timer.as_usize()]
                .set_handler_addr(VirtAddr::new(timer_interrupt_stub as *const () as u64));
        }
        idt[InterruptIndex::Keyboard.as_usize()].set_handler_fn(keyboard_interrupt_handler);
        idt[InterruptIndex::Network.as_usize()].set_handler_fn(network_interrupt_handler);
        idt[InterruptIndex::Mouse.as_usize()].set_handler_fn(mouse_interrupt_handler);
        idt[InterruptIndex::AtaPrimary.as_usize()].set_handler_fn(ata_primary_interrupt_handler);
        idt[InterruptIndex::AtaSecondary.as_usize()].set_handler_fn(ata_secondary_interrupt_handler);

        // Per-CPU local-APIC timer (R1-M3) and the LAPIC spurious vector. Shared IDT;
        // these only fire on CPUs that have started their LAPIC timer (the APs).
        // LAPIC timer uses an assembly stub (like the PIT timer) so the AP can save
        // and rewrite the full register state for preemptive context switching.
        unsafe {
            idt[super::apic::LAPIC_TIMER_VECTOR as usize]
                .set_handler_addr(VirtAddr::new(lapic_timer_stub as *const () as u64));
        }
        idt[super::apic::LAPIC_SPURIOUS_VECTOR as usize].set_handler_fn(lapic_spurious_handler);
        unsafe {
            idt[super::apic::KICK_VECTOR as usize]
                .set_handler_addr(VirtAddr::new(kick_stub as *const () as u64));
        }
        // Every other legacy vector gets a handler too: a spurious 8259 IRQ7/15
        // (or a line enabled without a driver) must not escalate to #NP/#DF.
        for (irq, h) in UNHANDLED_ISA.iter().enumerate() {
            if let Some(h) = h {
                idt[PIC_1_OFFSET as usize + irq].set_handler_fn(*h);
            }
        }
        idt[super::apic::TLB_SHOOTDOWN_VECTOR as usize].set_handler_fn(tlb_shootdown_handler);

        // Software syscall gate from Ring 3 via int 0x80.  This uses an
        // assembly stub so user GP registers are captured before Rust's
        // interrupt-function prologue can use them.
        unsafe {
            idt[super::usermode::SYSCALL_VECTOR as usize]
                .set_handler_addr(VirtAddr::new(syscall_interrupt_stub as *const () as u64))
                .set_privilege_level(PrivilegeLevel::Ring3);
        }
        
        idt
    };
}

/// تهيئة المقاطعات
pub fn init() {
    IDT.load();
    unsafe { PICS.lock().initialize() };
    // R6: unmask IRQ 11 (RTL8139 NIC, slave line 3) and IRQ 14 (ATA primary, slave
    // line 6) on the slave PIC so their interrupts are delivered. IRQ lines 8..15 map
    // to slave bits 0..7; the cascade (master IRQ2) is already enabled.
    unsafe {
        let mut slave_mask = x86_64::instructions::port::Port::<u8>::new(0xA1);
        let m: u8 = slave_mask.read();
        // Only IRQ 14 (ATA) here. The NIC routes the line its PCI config
        // actually reports (`rtl8139::init` → `route_device_irq`): a hardcoded
        // IRQ 11 was unmasked even when other devices (AC97, xHCI — no
        // handler) sat on it, and the IO-APIC switch then routed that line —
        // an endless level-triggered storm that starved every process.
        slave_mask.write(m & !(1 << 6));
    }
    // R6-P9: enable ATA primary completion interrupts (clear nIEN at the device).
    crate::drivers::ata::enable_irq();
    program_pit(); // raise the timer from the ~18 Hz BIOS default to TIMER_FREQ_HZ
    x86_64::instructions::interrupts::enable();
}

/// Load the shared IDT on an Application Processor. Unlike [`init`] it does NOT
/// touch the legacy PIC or PIT (those are BSP-global and already programmed); it
/// just points this CPU's IDTR at the shared descriptor table so exceptions are
/// handled. Interrupts are left disabled by the caller in R1-M1.
pub fn load_idt_ap() {
    IDT.load();
}

/// Does legacy line `irq` have a real driver handler (vs. the spurious stub)?
pub fn has_isa_handler(irq: u8) -> bool {
    matches!(irq, 0 | 1 | 11 | 12 | 14 | 15)
}

/// Route a device's legacy/PCI interrupt line to one of the fixed device
/// vectors (`idx`), on the IO-APIC (honouring MADT overrides) or the 8259.
/// Used by drivers whose line is only known at probe time (PCI INTx).
pub fn route_device_irq(line: u8, idx: InterruptIndex) -> bool {
    super::ioapic::route_pci(line, idx.as_u8())
}

/// Unmask legacy ISA line `irq` (IO-APIC or 8259, whichever is active).
pub fn unmask_irq(irq: u8) {
    super::ioapic::unmask(irq);
}

/// Mask legacy line `irq` (IO-APIC or 8259).
pub fn mask_irq(irq: u8) {
    super::ioapic::mask(irq);
}

/// End-of-interrupt for a legacy-line device interrupt.
#[inline]
pub fn irq_eoi(idx: InterruptIndex) {
    super::ioapic::eoi(idx.as_u8());
}

macro_rules! unhandled_isa {
    ($($name:ident = $irq:expr),* $(,)?) => {
        $(
            extern "x86-interrupt" fn $name(_f: InterruptStackFrame) {
                super::ioapic::eoi_unhandled(PIC_1_OFFSET + $irq);
            }
        )*
    };
}
unhandled_isa!(
    unhandled_irq2 = 2, unhandled_irq3 = 3, unhandled_irq4 = 4, unhandled_irq5 = 5,
    unhandled_irq6 = 6, unhandled_irq7 = 7, unhandled_irq8 = 8, unhandled_irq9 = 9,
    unhandled_irq10 = 10, unhandled_irq13 = 13,
);

type IsaHandler = extern "x86-interrupt" fn(InterruptStackFrame);
/// Spurious/unrouted handlers for the legacy vectors without a driver.
const UNHANDLED_ISA: [Option<IsaHandler>; 16] = [
    None, None,
    Some(unhandled_irq2), Some(unhandled_irq3), Some(unhandled_irq4), Some(unhandled_irq5),
    Some(unhandled_irq6), Some(unhandled_irq7), Some(unhandled_irq8), Some(unhandled_irq9),
    Some(unhandled_irq10), None, None, Some(unhandled_irq13), None, None,
];

// معالجات الاستثناءات

/// معالج نقطة التوقف
extern "x86-interrupt" fn breakpoint_handler(stack_frame: InterruptStackFrame) {
    if is_user_frame(&stack_frame) {
        let pid = current_fault_pid();
        super::memory::switch_to_kernel_address_space();
        crate::serial_println!(
            "[fault] user breakpoint: pid={} rip=0x{:x}",
            pid,
            stack_frame.instruction_pointer.as_u64()
        );
        finish_user_fault(pid, -5);
    }
    println!("[BREAKPOINT] {:?}", stack_frame);
}

/// Kill the faulting Ring-3 process for `what` (never returns), or — for a
/// kernel-mode fault — fall through so the caller can panic.
fn user_fault_or_continue(stack_frame: &InterruptStackFrame, what: &str, err: Option<u64>, status: i32) {
    if is_user_frame(stack_frame) {
        let pid = current_fault_pid();
        super::memory::switch_to_kernel_address_space();
        crate::serial_println!(
            "[fault] user {}: pid={} rip=0x{:x} err={:?}",
            what, pid, stack_frame.instruction_pointer.as_u64(), err
        );
        finish_user_fault(pid, status);
    }
}

/// Generate a handler that terminates a faulting user process and panics on a
/// kernel-mode fault (with or without a CPU error code).
macro_rules! user_or_panic_handler {
    ($name:ident, $what:expr, $status:expr) => {
        extern "x86-interrupt" fn $name(stack_frame: InterruptStackFrame) {
            user_fault_or_continue(&stack_frame, $what, None, $status);
            panic!("{}\n{:#?}", $what, stack_frame);
        }
    };
    ($name:ident, $what:expr, $status:expr, err) => {
        extern "x86-interrupt" fn $name(stack_frame: InterruptStackFrame, error_code: u64) {
            user_fault_or_continue(&stack_frame, $what, Some(error_code), $status);
            panic!("{} (err {:#x})\n{:#?}", $what, error_code, stack_frame);
        }
    };
}

user_or_panic_handler!(overflow_handler, "overflow (#OF)", -8);
user_or_panic_handler!(bound_range_handler, "bound range exceeded (#BR)", -11);
user_or_panic_handler!(device_not_available_handler, "device not available (#NM)", -8);
user_or_panic_handler!(x87_fp_handler, "x87 floating-point exception (#MF)", -8);
user_or_panic_handler!(simd_fp_handler, "SIMD floating-point exception (#XM)", -8);
user_or_panic_handler!(virtualization_handler, "virtualization exception (#VE)", -11);
user_or_panic_handler!(invalid_tss_handler, "invalid TSS (#TS)", -11, err);
user_or_panic_handler!(segment_not_present_handler, "segment not present (#NP)", -11, err);
user_or_panic_handler!(stack_segment_fault_handler, "stack-segment fault (#SS)", -11, err);
user_or_panic_handler!(alignment_check_handler, "alignment check (#AC)", -7, err);

/// #DB: a user process single-stepping itself (TF) is terminated (no debugger
/// exists to deliver the trap to). In kernel mode it can only be TF leaking in
/// from user RFLAGS: clear it in the saved frame and resume.
extern "x86-interrupt" fn debug_handler(mut stack_frame: InterruptStackFrame) {
    user_fault_or_continue(&stack_frame, "debug trap (#DB)", None, -5);
    unsafe {
        stack_frame.as_mut().update(|f| f.cpu_flags &= !0x100);
    }
}

/// NMI: nothing in this kernel raises one deliberately; log and continue.
extern "x86-interrupt" fn nmi_handler(stack_frame: InterruptStackFrame) {
    // Another CPU panicked and broadcast an NMI (klog::halt_other_cpus): park.
    if super::klog::is_panicking() {
        super::klog::park_cpu();
    }
    crate::serial_println!("[nmi] non-maskable interrupt at rip=0x{:x}", stack_frame.instruction_pointer.as_u64());
}

/// #MC: the CPU reports uncorrectable hardware corruption — not survivable.
extern "x86-interrupt" fn machine_check_handler(stack_frame: InterruptStackFrame) -> ! {
    panic!("MACHINE CHECK\n{:#?}", stack_frame);
}

/// معالج الخطأ المزدوج
extern "x86-interrupt" fn double_fault_handler(
    stack_frame: InterruptStackFrame,
    _error_code: u64,
) -> ! {
    // The usual cause: a kernel stack overflowed into its guard page, so the
    // CPU could not even push the #PF frame. Name the stack if that's it.
    let cr2 = x86_64::registers::control::Cr2::read().as_u64();
    if let Some((cpu, which)) = super::gdt::guard_page_owner(cr2) {
        panic!(
            "DOUBLE FAULT: kernel stack overflow — cpu{} {} stack hit its guard page (cr2={:#x})\n{:#?}",
            cpu, which, cr2, stack_frame
        );
    }
    panic!("DOUBLE FAULT\n{:#?}", stack_frame);
}

#[inline]
fn is_user_frame(stack_frame: &InterruptStackFrame) -> bool {
    (stack_frame.code_segment & 0x3) == 0x3
}

fn current_fault_pid() -> u64 {
    // Identify the faulting process by the ACTIVE address space (CR3) rather than
    // the cooperative `current_process`, which can lag what is actually running.
    // The faulting instruction ran against the live CR3, so this is the process
    // that actually faulted — using a stale `current_process` could blame/terminate
    // the wrong process. (Called before switching to the kernel address space, so
    // CR3 still points at the faulting process.)
    super::usermode::current_user_pid_by_cr3().unwrap_or(0)
}

/// The syscall stub's target when the frame's return RIP is outside the user
/// half (see `syscall_instruction_stub`): terminate the task with SIGSEGV
/// semantics instead of returning. Still on the kernel stack with GS = KPCB.
#[no_mangle]
extern "C" fn syscall_noncanonical_return() -> ! {
    let pid = current_fault_pid();
    crate::serial_println!("[fault] pid {} syscall return to non-canonical RIP; terminating", pid);
    finish_user_fault(pid, -11)
}

fn finish_user_fault(pid: u64, exit_status: i32) -> ! {
    super::memory::switch_to_kernel_address_space();

    if pid == 1 {
        crate::serial_println!("[fault] PID 1 faulted; resetting init context");
        super::scheduler::SCHEDULER.lock().reset_process(1);
    } else if pid != 0 {
        super::scheduler::terminate_process_with_exit(pid, exit_status);
    }

    let _ = super::scheduler::schedule();
    super::usermode::dispatch_current_scheduled();
    super::memory::switch_to_kernel_address_space();
    crate::shell::start();
    x86_64::instructions::interrupts::enable();
    loop {
        x86_64::instructions::hlt();
    }
}

/// معالج خطأ الصفحة
extern "x86-interrupt" fn page_fault_handler(
    mut stack_frame: InterruptStackFrame,
    error_code: PageFaultErrorCode,
) {
    use x86_64::registers::control::Cr2;
    let fault_addr = Cr2::read();

    // Lazily-backed user memory (demand-zero, anonymous VMA, copy-on-write,
    // memory-mapped file, zram-swapped page) is resolved by the memory subsystem
    // while the faulting process's CR3 is still active.
    let cr3 = x86_64::registers::control::Cr3::read().0.start_address();
    let write = error_code.contains(PageFaultErrorCode::CAUSED_BY_WRITE);
    let present = error_code.contains(PageFaultErrorCode::PROTECTION_VIOLATION);
    if error_code.contains(PageFaultErrorCode::USER_MODE) {
        // Ring 3 holds no kernel lock: the resolver may block on locks.
        // (Through an aligned stack: this trap can enter misaligned.)
        use super::memory::{oom::OomAction, with_aligned_stack, FaultOutcome};
        let mut outcome = FaultOutcome::NotHandled;
        with_aligned_stack(&mut || {
            outcome = super::memory::handle_user_fault(cr3, fault_addr.as_u64(), write, present)
        });
        match outcome {
            FaultOutcome::Handled => return,
            FaultOutcome::NotHandled => {}
            FaultOutcome::OutOfMemory => match {
                let mut action = OomAction::KillFaulting;
                with_aligned_stack(&mut || action = super::memory::oom::recover(cr3));
                action
            } {
                OomAction::Retry => return,
                OomAction::KillFaulting => {
                    let pid = current_fault_pid();
                    crate::serial_println!(
                        "[oom] killing pid={} (out of memory at addr={:?})",
                        pid, fault_addr
                    );
                    finish_user_fault(pid, -9);
                }
            },
            FaultOutcome::LimitExceeded => {
                let pid = current_fault_pid();
                crate::serial_println!(
                    "[mem] pid={} exceeded its memory limit (RLIMIT_RSS / sandbox) at addr={:?} — killed",
                    pid, fault_addr
                );
                finish_user_fault(pid, -12);
            }
        }
    } else if fault_addr.as_u64() < 0x0000_8000_0000_0000 {
        // Kernel touching user memory (a syscall copy): resolve with bounded
        // locking — this CPU may hold kernel locks.
        let mut ok = false;
        super::memory::with_aligned_stack(&mut || {
            ok = super::memory::kernel_prefault(cr3, fault_addr.as_u64(), write)
        });
        if ok {
            return;
        }
        // The page vanished under a validated syscall copy (a sibling thread
        // unmapped it on another CPU): fail the copy with EFAULT, don't panic.
        if let Some(fixup) = super::memory::user_copy_fixup(stack_frame.instruction_pointer.as_u64()) {
            unsafe {
                stack_frame.as_mut().update(|f| f.instruction_pointer = VirtAddr::new(fixup));
            }
            return;
        }
    }

    if is_user_frame(&stack_frame) {
        let pid = current_fault_pid();
        // Walk the user stack (the faulting process's CR3 is still active) for
        // return addresses in the user text range — the call chain that led to the
        // fault, so a crash inside a leaf like memcpy can be traced to its caller.
        // Each read is SMAP-safe and PRESENT-checked, so it can never nest-fault.
        let cr3 = x86_64::registers::control::Cr3::read().0.start_address();
        let ursp = stack_frame.stack_pointer.as_u64();
        let mut bt = [0u64; 8];
        let mut n = 0usize;
        let mut off = 0u64;
        while n < bt.len() && off < 1024 {
            if let Some(v) = super::memory::read_user_u64_diag(cr3, ursp.wrapping_add(off)) {
                if (0x0800_0000..0x0a00_0000).contains(&v) {
                    bt[n] = v;
                    n += 1;
                }
            }
            off += 8;
        }
        crate::serial_println!(
            "[fault] user page fault: pid={} cpu={} cr3={:#x} addr={:?} rip=0x{:x} rsp=0x{:x} err={:?}",
            pid,
            super::smp::cpu_index(),
            cr3.as_u64(),
            fault_addr,
            stack_frame.instruction_pointer.as_u64(),
            ursp,
            error_code
        );
        super::memory::switch_to_kernel_address_space();
        // Classify the address vs the faulting stack pointer: |addr - rsp| small ⇒
        // the access is the frame itself (true stack growth, or rsp corrupted to a
        // wild value); far from rsp ⇒ a stray/dangling POINTER deref, not the stack.
        let d = (fault_addr.as_u64() as i64).wrapping_sub(ursp as i64);
        crate::serial_println!(
            "[fault] addr-rsp={} ({}); {}",
            d,
            if d.unsigned_abs() < 0x10000 { "near rsp: stack growth / corrupted rsp" } else { "far from rsp: stray pointer deref" },
            if fault_addr.as_u64() >= 0x0000_7F00_0000_0000 { "in stack VA window" } else { "NOT in stack window" }
        );
        // Explicit guard-page hit (a reserved non-present page) ⇒ overflow/underflow
        // into a guarded region. Surfaced distinctly from a generic segfault.
        if super::memory::protection::is_guard_fault(pid, fault_addr) {
            crate::serial_println!("[fault] GUARD PAGE hit: pid={} addr={:?} — buffer/stack overflow", pid, fault_addr);
        }
        crate::serial_println!("[fault] user backtrace (text addrs): {:#x?}", &bt[..n]);
        finish_user_fault(pid, -14);
    }

    panic!(
        "PAGE FAULT\nAddress: {:?}\nError: {:?}\n{:#?}",
        fault_addr,
        error_code,
        stack_frame
    );
}

/// LAPIC-timer scheduler entry for Application Processors (R1-M4b). Mirrors
/// `timer_interrupt_entry` but is per-CPU and EOIs the local APIC. Global wakeups,
/// CPU-time accounting and the heartbeat stay on the BSP's PIT path — APs only
/// dispatch/preempt their own current process from the SHARED run queue.
#[no_mangle]
pub extern "C" fn lapic_timer_entry(regs: *mut crate::kernel::syscall::SyscallSavedRegisters) {
    let regs = unsafe { &mut *regs };

    // EOI first: the idle-dispatch branch below is noreturn, and the LAPIC must be
    // free to deliver the next timer interrupt to this CPU.
    super::apic::eoi();
    super::smp::ap_timer_tick(super::smp::cpu_index() as u32);
    // CPU-time accounting for the task on this AP, then expired one-shot timers
    // (sleep / futex timeouts) — every CPU's tick drains the shared timer heap.
    x86_64::instructions::interrupts::without_interrupts(|| super::scheduler::SCHEDULER.lock().charge_tick());
    super::timer::run_expired();

    if crate::shell::command_active() {
        return;
    }

    let from_user = (regs.cs & 0x3) == 0x3;
    if !from_user {
        // AP idle (kernel address space active): pull a ready process from the
        // shared run queue and run it — UNLESS a user process's PML4 is active
        // (we're inside that process's syscall on this AP), in which case let the
        // syscall finish (mirrors the BSP guard).
        let in_user_syscall = {
            let (frame, _) = x86_64::registers::control::Cr3::read();
            super::process::PROCESS_MANAGER
                .lock()
                .pid_for_page_table(frame.start_address().as_u64())
                .map_or(false, |p| p != 0)
        };
        if !in_user_syscall {
            // An idle CPU must still answer cross-CPU kill requests, or a
            // process whose threads ran here would never be torn down (its
            // parent's wait() would hang) until this CPU next ran user code.
            let _ = super::scheduler::process_kill_requests();
            let _ = super::scheduler::SCHEDULER.lock().schedule();
            super::usermode::dispatch_current_scheduled();
        }
        return;
    }

    // Cross-CPU kill (R1-M4c): if a process was condemned on THIS CPU, switch off
    // its address space now at this safe ring-3 preemption point (the last
    // condemned CPU also tears it down). If we were running one of its threads,
    // we must not resume it — dispatch the next task instead.
    if super::scheduler::process_kill_requests() {
        super::usermode::dispatch_or_idle();
    }

    // Preemptive user→user switch on this AP (unit = thread).
    preempt_user_frame(regs);
}

/// Preempt the Ring-3 task interrupted in `regs` (a full-register stub frame)
/// in favour of the next ready task, rewriting the frame so the stub's
/// `iretq` resumes that task. No-op when it is the only runnable task.
fn preempt_user_frame(regs: &mut crate::kernel::syscall::SyscallSavedRegisters) {
    let running = match super::usermode::current_user_tid() {
        Some((t, _)) if t != 0 => t,
        _ => return,
    };
    let ctx = ctx_from_timer_frame(regs);
    super::process::PROCESS_MANAGER.lock().save_full_context(running, ctx);
    let next = super::scheduler::SCHEDULER.lock().preempt_switch(running);
    if next == running {
        return;
    }
    let next_ctx = match super::process::PROCESS_MANAGER.lock().full_context(next) {
        Some(c) => c,
        None => return,
    };
    super::usermode::switch_to_process_address_space(next);
    super::thread::switch_in(next);
    write_timer_frame(regs, &next_ctx);
}

/// `KICK_VECTOR` entry: the BSP's one-shot deadline timer, or a reschedule IPI
/// sent to an idle CPU that just had work queued for it. Drains expired timers
/// and, when this CPU is idle (kernel frame, no user syscall in flight),
/// dispatches the next task immediately instead of at the next tick. A CPU
/// busy in user mode is preempted when a task just woken onto its queue is
/// entitled to it (`Scheduler::wants_preempt`); otherwise the woken task waits
/// for the next preemption tick (≤ 10 ms).
#[no_mangle]
pub extern "C" fn kick_entry(regs: *mut crate::kernel::syscall::SyscallSavedRegisters) {
    let regs = unsafe { &mut *regs };
    super::apic::eoi();
    super::smp::kick_received();
    super::timer::on_oneshot();

    if crate::shell::command_active() {
        return;
    }
    if (regs.cs & 0x3) == 0x3 {
        // Busy in Ring 3: switch now if a just-woken task is entitled to the
        // CPU (wake preemption), else leave it to the next tick.
        if super::scheduler::process_kill_requests() {
            super::usermode::dispatch_or_idle();
        }
        let preempt = super::scheduler::SCHEDULER.lock().wants_preempt_here();
        if preempt {
            preempt_user_frame(regs);
        }
        return;
    }
    let in_user_syscall = {
        let (frame, _) = x86_64::registers::control::Cr3::read();
        super::process::PROCESS_MANAGER
            .lock()
            .pid_for_page_table(frame.start_address().as_u64())
            .map_or(false, |p| p != 0)
    };
    if in_user_syscall {
        return;
    }
    // Idle: same hand-off as the idle branch of the timer paths.
    let idle = super::scheduler::SCHEDULER.lock().current_tid().is_none();
    if !idle {
        return;
    }
    let _ = super::scheduler::process_kill_requests();
    let _ = super::scheduler::SCHEDULER.lock().schedule();
    super::usermode::dispatch_current_scheduled();
}

/// Local-APIC spurious interrupt — just acknowledge (no EOI required for spurious
/// per the SDM, but harmless and keeps the vector from faulting).
extern "x86-interrupt" fn lapic_spurious_handler(_stack_frame: InterruptStackFrame) {
    super::apic::eoi();
}

/// TLB shootdown IPI (R1-M5): flush this CPU's TLB and acknowledge.
extern "x86-interrupt" fn tlb_shootdown_handler(_stack_frame: InterruptStackFrame) {
    super::smp::on_tlb_shootdown_ipi();
}

/// General protection fault handler
extern "x86-interrupt" fn general_protection_fault_handler(
    stack_frame: InterruptStackFrame,
    error_code: u64,
) {
    if is_user_frame(&stack_frame) {
        let pid = current_fault_pid();
        super::memory::switch_to_kernel_address_space();
        crate::serial_println!(
            "[fault] user general protection fault: pid={} rip=0x{:x} err={}",
            pid,
            stack_frame.instruction_pointer.as_u64(),
            error_code
        );
        finish_user_fault(pid, -13);
    }

    panic!("GENERAL PROTECTION FAULT\nError: {}\n{:#?}", error_code, stack_frame);
}

/// Invalid opcode handler
extern "x86-interrupt" fn invalid_opcode_handler(stack_frame: InterruptStackFrame) {
    if is_user_frame(&stack_frame) {
        let pid = current_fault_pid();
        super::memory::switch_to_kernel_address_space();
        crate::serial_println!(
            "[fault] user invalid opcode: pid={} rip=0x{:x}",
            pid,
            stack_frame.instruction_pointer.as_u64()
        );
        finish_user_fault(pid, -4);
    }

    panic!("INVALID OPCODE\n{:#?}", stack_frame);
}

/// Divide error handler
extern "x86-interrupt" fn divide_error_handler(stack_frame: InterruptStackFrame) {
    if is_user_frame(&stack_frame) {
        let pid = current_fault_pid();
        super::memory::switch_to_kernel_address_space();
        crate::serial_println!(
            "[fault] user divide error: pid={} rip=0x{:x}",
            pid,
            stack_frame.instruction_pointer.as_u64()
        );
        finish_user_fault(pid, -8);
    }

    panic!("DIVIDE BY ZERO\n{:#?}", stack_frame);
}

// معالجات مقاطعات الأجهزة

/// Build a full `CpuContext` snapshot from the stub-saved register frame.
fn ctx_from_timer_frame(
    f: &crate::kernel::syscall::SyscallSavedRegisters,
) -> super::process::CpuContext {
    super::process::CpuContext {
        gpr: [
            f.rax, f.rbx, f.rcx, f.rdx, f.rdi, f.rsi, f.rbp, f.r8, f.r9, f.r10,
            f.r11, f.r12, f.r13, f.r14, f.r15,
        ],
        rip: f.rip,
        rsp: f.user_rsp,
        rflags: f.rflags,
        cs: f.cs,
        ss: f.ss,
    }
}

/// Overwrite the stub-saved register frame with a process's snapshot, so the
/// stub epilogue `iretq`s into that process with all registers restored.
fn write_timer_frame(
    f: &mut crate::kernel::syscall::SyscallSavedRegisters,
    c: &super::process::CpuContext,
) {
    f.rax = c.gpr[0];  f.rbx = c.gpr[1];  f.rcx = c.gpr[2];  f.rdx = c.gpr[3];
    f.rdi = c.gpr[4];  f.rsi = c.gpr[5];  f.rbp = c.gpr[6];  f.r8 = c.gpr[7];
    f.r9 = c.gpr[8];   f.r10 = c.gpr[9];  f.r11 = c.gpr[10]; f.r12 = c.gpr[11];
    f.r13 = c.gpr[12]; f.r14 = c.gpr[13]; f.r15 = c.gpr[14];
    f.rip = c.rip;
    f.cs = c.cs;
    f.rflags = c.rflags;
    f.user_rsp = c.rsp;
    f.ss = c.ss;
}

/// Rust half of the preemptive timer interrupt (entered from `timer_interrupt_stub`
/// with a pointer to all saved GP registers + the CPU interrupt frame).
///
/// - **Shell builtin active** → tick only (never abandon the kernel command stack).
/// - **Kernel frame** → drive wakeups + scheduler, and launch a ready user process
///   (this is how the idle loop hands the CPU to Ring 3). Never preempt kernel code.
/// - **User frame** → snapshot the running process (identified by CR3), round-robin
///   to the next ready process, and rewrite the on-stack frame so the stub returns
///   into it. This is real preemption: a user process can be switched out at any
///   instruction with its complete register state preserved.
#[no_mangle]
pub extern "C" fn timer_interrupt_entry(
    regs: *mut crate::kernel::syscall::SyscallSavedRegisters,
) {
    let regs = unsafe { &mut *regs };

    let now = TICKS.fetch_add(1, Ordering::Relaxed).saturating_add(1);
    crate::kernel::vdso::on_tick(now); // R8: publish tick/uptime/clock to the vDSO page
    irq_eoi(InterruptIndex::Timer);
    super::ioapic::tick(); // IRQ-storm window
    // Expired one-shot timers (sleep / futex timeouts, see kernel::timer), and
    // the lock watchdog (logs a lock held > spinlock::HOLD_WARN_MS).
    super::timer::run_expired();
    super::spinlock::watchdog();
    // R6: deliver the timer IRQ as an event to any user-space subscriber (the
    // IRQ→message wakeup primitive; reliable source for the mechanism).
    crate::kernel::irq_msg::on_irq(0);
    // USB (xHCI) is polled: drain its event ring and deliver HID input.
    crate::drivers::xhci::poll(now);

    // DIAGNOSTIC heartbeat (~every 5 s at 100 Hz). If these keep printing while the
    // UI is frozen, the kernel/timer is alive and the freeze is in userspace (a
    // dead/looping compositor); if they STOP, the kernel itself is wedged (e.g. a
    // spinlock deadlock). `try_lock` so the heartbeat itself can never deadlock —
    // "(sched busy)" means SCHEDULER was held when the tick fired.
    // Only at `loglevel=7` (debug) — at the default level it flooded the console.
    if now % 500 == 0 && crate::kernel::klog::console_level() >= 7 {
        let cmd = crate::shell::command_active();
        let cr3 = x86_64::registers::control::Cr3::read().0.start_address().as_u64();
        let cur_ready = super::scheduler::SCHEDULER
            .try_lock()
            .map(|s| (s.current_pid().unwrap_or(0), s.ready_count()));
        let pm_info = super::process::PROCESS_MANAGER.try_lock().map(|pm| {
            let (sl, bl, wa, rdy, run) = pm.debug_state_counts();
            let (sq_len, min_wake) = pm.debug_sleep_queue();
            // pid whose page table == the active CR3: what the idle-dispatch's
            // `in_user_syscall` guard sees. Non-zero here while idle means dispatch
            // is being skipped (CR3 stuck on a user space) → woken tasks never run.
            let cr3_pid = pm.pid_for_page_table(cr3).unwrap_or(u64::MAX);
            (sl, bl, wa, rdy, run, sq_len, min_wake, cr3_pid)
        });
        match (cur_ready, pm_info) {
            (Some((cur, ready)), Some((sl, bl, wa, rdy, run, sq, mw, cr3pid))) => crate::serial_println!(
                "[hb] now={} cur={} readyq={} run={} ready={} sleeping={} blk={} wait={} sleepq={} minwake={} cr3pid={} cmd={}",
                now, cur, ready, run, rdy, sl, bl, wa, sq, mw, cr3pid as i64, cmd
            ),
            _ => crate::serial_println!("[hb] now={} (locks busy) cmd={}", now, cmd),
        }
        // Per-CPU user-dispatch counts: proves APs (cpu>0) are running user code.
        if super::smp::cpu_count() > 1 {
            crate::serial_println!(
                "[hb] user-dispatches per cpu: c0={} c1={} c2={} c3={}",
                super::smp::user_dispatch_count(0),
                super::smp::user_dispatch_count(1),
                super::smp::user_dispatch_count(2),
                super::smp::user_dispatch_count(3),
            );
        }
        // R6: NIC IRQ count + RX delivery split — proves RX is interrupt-driven
        // (rx_via_irq > 0 means the handler is draining the ring, not the poll path).
        let (rx_irq, rx_poll, rx_inject) = crate::drivers::network::rx_counters();
        crate::serial_println!(
            "[hb] nic: irq_line={} irq_count={} rx_via_irq={} rx_via_poll={} rx_via_inject={} netd_owns_rx={}; ata: irq_count={}",
            crate::drivers::rtl8139::irq_line(),
            crate::drivers::rtl8139::irq_count(),
            rx_irq,
            rx_poll,
            rx_inject,
            crate::drivers::network::netd_owns_rx(),
            crate::drivers::ata::irq_count(),
        );
        let (blk_total, blk_irq) = crate::drivers::ata::blk_read_stats();
        if blk_total > 0 {
            crate::serial_println!(
                "[hb] blk: irq_driven_reads={}/{} (interrupt-driven block I/O via fsd)",
                blk_irq, blk_total,
            );
        }
        super::scheduler::heartbeat_report();
        let (cap_hits, cap_misses) = crate::kernel::security::cap_cache_stats();
        if cap_hits + cap_misses > 0 {
            crate::serial_println!(
                "[hb] R4 cap-cache: {} hits / {} misses (lock-free check_permission)",
                cap_hits, cap_misses,
            );
        }
    }

    if crate::shell::command_active() {
        return;
    }

    let from_user = (regs.cs & 0x3) == 0x3;
    if !from_user {
        // Kernel-mode tick: advance wakeups, then hand off to a ready user
        // process — but ONLY when the CPU is truly idle (the kernel address space
        // is active). If a user process's private PML4 is active in CR3, we are
        // in kernel mode *inside that process's syscall*; dispatching away here
        // (`dispatch_current_scheduled` is noreturn) would abandon the in-flight
        // syscall and later resume the process from a stale, pre-syscall context.
        // Under heavy syscall load (e.g. a multi-MB `fb_present` every frame while
        // dragging) a timer tick lands inside the copy often, which corrupts the
        // process's register state → sporadic null-pointer writes. In that case
        // just tick and let the syscall finish; normal preemption resumes once it
        // returns to user mode.
        super::scheduler::on_timer_tick(now);
        let in_user_syscall = {
            let (frame, _) = x86_64::registers::control::Cr3::read();
            super::process::PROCESS_MANAGER
                .lock()
                .pid_for_page_table(frame.start_address().as_u64())
                .map_or(false, |p| p != 0)
        };
        if !in_user_syscall {
            // An idle CPU must still answer cross-CPU kill requests, or a
            // process whose threads ran here would never be torn down (its
            // parent's wait() would hang) until this CPU next ran user code.
            let _ = super::scheduler::process_kill_requests();
            let _ = super::scheduler::schedule();
            super::usermode::dispatch_current_scheduled();
        }
        return;
    }

    // Cross-CPU kill (R1-M4c): switch off (and, if last, tear down) a process
    // condemned to this CPU at this safe ring-3 point; if we were running one of
    // its threads, dispatch the next task instead.
    if super::scheduler::process_kill_requests() {
        super::usermode::dispatch_or_idle();
    }

    // ── Preemptive user→user switch (unit = thread) ──────────────────────────
    let running = match super::usermode::current_user_tid() {
        Some((t, _)) if t != 0 => t,
        _ => return,
    };

    // Snapshot the interrupted process's complete register state into its PCB.
    let ctx = ctx_from_timer_frame(regs);
    super::process::PROCESS_MANAGER.lock().save_full_context(running, ctx);

    super::scheduler::on_timer_tick(now);
    let next = super::scheduler::SCHEDULER.lock().preempt_switch(running);
    if next == running {
        return; // only runnable process — resume it unchanged
    }

    let next_ctx = match super::process::PROCESS_MANAGER.lock().full_context(next) {
        Some(c) => c,
        None => return,
    };
    // Switch CR3 to the next process, then rewrite the on-stack frame. The kernel
    // stack and these helpers stay mapped across the switch (kernel mappings are
    // present in every process PML4), and the stub epilogue iretqs into `next`.
    super::usermode::switch_to_process_address_space(next);
    super::thread::switch_in(next);
    write_timer_frame(regs, &next_ctx);
}

/// معالج مقاطعة لوحة المفاتيح
extern "x86-interrupt" fn keyboard_interrupt_handler(stack_frame: InterruptStackFrame) {
    use x86_64::instructions::port::Port;
    use pc_keyboard::{DecodedKey, HandleControl, Keyboard, ScancodeSet1};
    use crate::drivers::keyboard::DynLayout;

    let came_from_user = is_user_frame(&stack_frame);
    let interrupted_pid = if came_from_user {
        let pid = super::scheduler::SCHEDULER.lock().current_pid();
        super::memory::switch_to_kernel_address_space();
        pid
    } else {
        None
    };

    lazy_static! {
        // `DynLayout` dispatches on the runtime-selected layout id
        // (`sys_kbd_set_layout`): US, UK, AZERTY, QWERTZ, Arabic, Dvorak, Colemak.
        static ref KEYBOARD: Mutex<Keyboard<DynLayout, ScancodeSet1>> = Mutex::new(
            Keyboard::new(ScancodeSet1::new(), DynLayout, HandleControl::MapLettersToUnicode)
        );
    }

    // `raw_event` = the physical key + down/up (for the window manager's
    // key-event queue); `decoded_key` = what it types, as before.
    let mut raw_event: Option<(pc_keyboard::KeyCode, bool)> = None;
    let decoded_key = {
        let mut keyboard = KEYBOARD.lock();
        let mut port = Port::new(0x60);

        let scancode: u8 = unsafe { port.read() };
        match keyboard.add_byte(scancode) {
            Ok(Some(key_event)) => {
                // Track Shift/Ctrl/Alt state ourselves: pc_keyboard consumes
                // modifier keys internally (process_keyevent returns None for them),
                // so without this `get_modifiers()` would never see Shift — and the
                // GUI's Shift+Arrow (selection) / Ctrl+Arrow (word nav) escape
                // sequences would never carry their xterm modifier param.
                use pc_keyboard::KeyState;
                let pressed = matches!(key_event.state, KeyState::Down | KeyState::SingleShot);
                crate::drivers::keyboard::update_modifier(key_event.code, pressed);
                raw_event = Some((key_event.code, pressed));
                keyboard.process_keyevent(key_event)
            }
            _ => None,
        }
    };

    irq_eoi(InterruptIndex::Keyboard);

    // Route keystrokes either to a foreground Ring-3 process (via the stdin
    // byte queue, drained by read(fd=0)) or, if none owns the terminal, to the
    // interactive shell's line editor.
    let _ = interrupted_pid;

    // A synchronous kernel builtin is running: don't re-enter the line editor
    // (it would recurse). Capture Ctrl+C as an interrupt request; buffer any
    // other key as type-ahead.
    if crate::shell::command_active() {
        if let Some(DecodedKey::Unicode(c)) = decoded_key {
            if c == '\u{0003}' {
                crate::shell::request_interrupt();
            } else {
                crate::drivers::keyboard::stdin_push_char(c);
            }
        }
        return;
    }

    let foreground = crate::shell::foreground_pid();
    // When a userspace compositor owns the display, the GUI has the keyboard:
    // queue keys for it to drain (via sys_kbd_poll) rather than the kernel shell.
    let to_gui = foreground.is_some() || crate::drivers::mouse::is_graphics_owned();

    // Window-manager key events: once the compositor opted in, the GUI gets
    // every key down/up (with modifiers + the bytes it types) on that queue
    // instead of the byte stream, so it can intercept global shortcuts.
    if to_gui && crate::drivers::mouse::is_graphics_owned() && crate::drivers::keyboard::event_mode() {
        if let Some((code, down)) = raw_event {
            crate::drivers::keyboard::push_key_event(code, down, if down { decoded_key } else { None });
            super::scheduler::wake_io_queue("kbd", 8);
        }
    } else if let Some(key) = decoded_key {
        if to_gui {
            match key {
                DecodedKey::Unicode(character) => {
                    crate::drivers::keyboard::stdin_push_char(character);
                }
                DecodedKey::RawKey(raw) => {
                    crate::drivers::keyboard::stdin_push_special(raw);
                }
            }
            super::scheduler::wake_io_queue("kbd", 8);
        } else {
            match key {
                DecodedKey::Unicode(character) => {
                    crate::shell::handle_key(character);
                    super::scheduler::wake_io_queue("kbd", 8);
                }
                DecodedKey::RawKey(key) => {
                    crate::shell::handle_special_key(key);
                    super::scheduler::wake_io_queue("kbd", 8);
                }
            }
        }
    }

    if super::usermode::take_dispatch_request() {
        if came_from_user {
            super::scheduler::SCHEDULER.lock().save_current_user_context(
                stack_frame.instruction_pointer.as_u64(),
                stack_frame.stack_pointer.as_u64(),
                stack_frame.cpu_flags,
                stack_frame.code_segment,
                stack_frame.stack_segment,
            );
        }
        let _ = super::scheduler::schedule();
        super::usermode::dispatch_current_scheduled();
    }

    if let Some(pid) = interrupted_pid {
        super::usermode::switch_to_process_address_space(pid);
    }
}

/// PS/2 mouse interrupt handler (IRQ 12). Reads the packet byte, advances the
/// cursor, and repaints it. Touches only kernel-mapped state (the framebuffer
/// window + the cursor static), so no address-space switch is needed.
extern "x86-interrupt" fn mouse_interrupt_handler(_stack_frame: InterruptStackFrame) {
    crate::drivers::mouse::on_irq();
    irq_eoi(InterruptIndex::Mouse);
}

/// RTL8139 NIC interrupt handler (IRQ 11) — R6 interrupt-driven RX. Acks the card's
/// ISR (raw port I/O, no NIC lock — safe in interrupt context) and, on RX-OK, raises
/// the NIC RX event line so a subscribed netd wakes (`irq_msg`). Frame draining stays
/// on the existing path for now (sub-step 1: signal only); a shared/spurious IRQ
/// (ISR == 0) just EOIs.
extern "x86-interrupt" fn network_interrupt_handler(_stack_frame: InterruptStackFrame) {
    let isr = crate::drivers::rtl8139::ack_irq();
    if isr & 0x01 != 0 {
        // ROK. If netd owns the RX ring (R6-P5), just wake it — netd is the sole
        // drainer (via SYS_NET_RX) and feeds the kernel by injection. Otherwise the
        // kernel drains here: `poll_recv_try` never blocks (try_lock); a budget caps
        // time spent in the handler under a flood.
        if crate::drivers::network::netd_owns_rx() {
            crate::kernel::irq_msg::on_irq(11);
        } else {
            let mut budget = 64;
            while budget > 0 {
                match crate::drivers::rtl8139::poll_recv_try() {
                    Some(frame) => crate::drivers::network::rx_irq_deliver(frame),
                    None => break,
                }
                budget -= 1;
            }
        }
    }
    irq_eoi(InterruptIndex::Network);
}

/// ATA Primary interrupt handler (IRQ 14) — R6-P9 completion signaling.
extern "x86-interrupt" fn ata_primary_interrupt_handler(_stack_frame: InterruptStackFrame) {
    // Ack the drive (read status → deassert INTRQ) + count the completion, and raise
    // the ATA completion event line so a user-space block driver can block on it. The
    // PIO transfer itself stays polled; this never touches the ATA lock (deadlock-free).
    crate::drivers::ata::ack_irq();
    crate::kernel::irq_msg::on_irq(crate::drivers::ata::ATA_PRIMARY_IRQ_LINE);
    irq_eoi(InterruptIndex::AtaPrimary);
}

/// ATA Secondary interrupt handler (IRQ 15)
extern "x86-interrupt" fn ata_secondary_interrupt_handler(_stack_frame: InterruptStackFrame) {
    // Just acknowledge the interrupt - disk operations use polling
    irq_eoi(InterruptIndex::AtaSecondary);
}
