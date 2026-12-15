//! User-mode bootstrap scaffolding.
//!
//! This module prepares Ring 3 selectors and provides a bootstrap path that can
//! transfer execution to user-space via `iretq`.

#[cfg(target_arch = "x86_64")]
use core::arch::asm;
use core::sync::atomic::{AtomicBool, Ordering};

use super::gdt;
use super::process::{CpuContext, PROCESS_MANAGER};
use super::scheduler::{ProcessId, SCHEDULER};
use crate::kernel::memory;
use x86_64::PhysAddr;

pub const SYSCALL_VECTOR: u8 = 0x80;

/// Register snapshot in the exact memory order `enter_task` expects:
/// 15 GPRs (rax..r15) followed by the iretq frame (rip, cs, rflags, rsp, ss).
/// Identical layout to the on-stack `SyscallSavedRegisters`.
#[cfg(target_arch = "x86_64")]
#[repr(C)]
#[derive(Clone, Copy)]
struct TaskFrame {
    gpr: [u64; 15],
    rip: u64,
    cs: u64,
    rflags: u64,
    rsp: u64,
    ss: u64,
}

#[cfg(target_arch = "x86_64")]
impl TaskFrame {
    fn from_ctx(c: &CpuContext) -> Self {
        TaskFrame {
            gpr: c.gpr,
            rip: c.rip,
            cs: c.cs,
            rflags: c.rflags,
            rsp: c.rsp,
            ss: c.ss,
        }
    }
}

// Resume a task with a *complete* register restore, then `iretq` into Ring 3.
// rdi = &TaskFrame, rsi = kernel stack top. Resetting rsp to the TSS stack top
// keeps stale frames from accumulating across entries.
#[cfg(target_arch = "x86_64")]
core::arch::global_asm!(
    r#"
    .global enter_task
enter_task:
    mov rsp, rsi
    push qword ptr [rdi + 152]   # ss
    push qword ptr [rdi + 144]   # rsp (user)
    push qword ptr [rdi + 136]   # rflags
    push qword ptr [rdi + 128]   # cs
    push qword ptr [rdi + 120]   # rip
    mov rax, [rdi + 0]
    mov rbx, [rdi + 8]
    mov rcx, [rdi + 16]
    mov rdx, [rdi + 24]
    mov rsi, [rdi + 40]
    mov rbp, [rdi + 48]
    mov r8,  [rdi + 56]
    mov r9,  [rdi + 64]
    mov r10, [rdi + 72]
    mov r11, [rdi + 80]
    mov r12, [rdi + 88]
    mov r13, [rdi + 96]
    mov r14, [rdi + 104]
    mov r15, [rdi + 112]
    mov rdi, [rdi + 32]
    iretq
    "#
);

#[cfg(target_arch = "x86_64")]
extern "C" {
    fn enter_task(frame: *const TaskFrame, kstack_top: u64) -> !;
}

/// PER-CPU staging buffer for `enter_task`. It must live outside the kernel stack
/// because `enter_task` resets rsp to the stack top before reading it, and the
/// iretq-frame pushes would otherwise clobber a stack local. One slot per CPU so
/// two CPUs dispatching to Ring 3 at the same time don't race on a shared buffer.
#[cfg(target_arch = "x86_64")]
const NCPU: usize = crate::kernel::gdt::MAX_CPUS;
#[cfg(target_arch = "x86_64")]
static mut DISPATCH_FRAME: [TaskFrame; NCPU] = [const {
    TaskFrame { gpr: [0; 15], rip: 0, cs: 0, rflags: 0x202, rsp: 0, ss: 0 }
}; NCPU];

/// Resume `ctx` (a full register snapshot) in Ring 3. Noreturn.
///
/// # Safety
/// `ctx` must describe a valid user context (mapped rip/rsp, Ring-3 selectors)
/// and the caller must already have switched CR3 to the target's address space.
#[cfg(target_arch = "x86_64")]
unsafe fn resume_task(ctx: &CpuContext) -> ! {
    let cpu = crate::kernel::smp::cpu_index().min(NCPU - 1);
    DISPATCH_FRAME[cpu] = TaskFrame::from_ctx(ctx);
    let kst = gdt::kernel_stack_top();
    gdt::reset_gs_bases();
    enter_task(&raw const DISPATCH_FRAME[cpu], kst)
}

/// aarch64: resume `ctx` at EL0 on this CPU's reset trap stack (`eret`).
#[cfg(target_arch = "aarch64")]
unsafe fn resume_task(ctx: &CpuContext) -> ! {
    let kst = gdt::kernel_stack_top();
    unsafe { crate::arm64::exceptions::enter_user(ctx, kst) }
}

/// Identify the user PROCESS currently on the CPU by matching CR3 against each
/// PCB's page-table physical address. Robust against the cooperative scheduler's
/// `current_process` being momentarily out of sync with what is actually running.
/// Returns the thread-group leader (threads share their leader's PML4); use
/// [`current_user_tid`] for the running thread.
pub fn current_user_pid_by_cr3() -> Option<ProcessId> {
    let (frame, _) = x86_64::registers::control::Cr3::read();
    let phys = frame.start_address().as_u64();
    // Drop the PROCESS_MANAGER lock before touching SCHEDULER to keep a single
    // global lock order (SCHEDULER → PROCESS_MANAGER everywhere else).
    let by_cr3 = { PROCESS_MANAGER.lock().pid_for_page_table(phys) };
    by_cr3.or_else(|| SCHEDULER.lock().current_pid().filter(|p| *p != 0))
}

/// Identify the user TASK running on this CPU as `(tid, tgid)`. The address
/// space (CR3) names the process; the scheduler's per-CPU `current` slot names
/// which of its threads this CPU dispatched. The slot is trusted only when it
/// belongs to the CR3 process — otherwise the process's main thread is assumed
/// (the pre-thread behaviour), so a stale slot can never make a syscall act on
/// another process's thread.
pub fn current_user_tid() -> Option<(ProcessId, ProcessId)> {
    let (frame, _) = x86_64::registers::control::Cr3::read();
    let phys = frame.start_address().as_u64();
    let by_cr3 = { PROCESS_MANAGER.lock().pid_for_page_table(phys) };
    let cur = SCHEDULER.lock().current_task();
    match (by_cr3, cur) {
        (Some(leader), Some((tid, tgid))) if tgid == leader && tid != 0 => Some((tid, leader)),
        (Some(leader), _) => Some((leader, leader)),
        (None, Some((tid, tgid))) if tid != 0 => Some((tid, tgid)),
        _ => None,
    }
}

static DISPATCH_REQUESTED: AtomicBool = AtomicBool::new(false);

pub struct UserBootstrapContext {
    pub rip: u64,
    pub rsp: u64,
    pub rflags: u64,
    pub cs: u64,
    pub ss: u64,
}

pub fn init() {
    crate::serial_println!("[usermode] Ring 3 bootstrap initialized");
}

/// Request a Ring 3 dispatch after the current interrupt path reaches a safe
/// point.  This lets shell commands avoid waiting for the next PIT tick while
/// still keeping noreturn Ring 3 entry out of lock-held command code.
pub fn request_dispatch() {
    DISPATCH_REQUESTED.store(true, Ordering::Release);
}

/// Consume a pending dispatch request.
pub fn take_dispatch_request() -> bool {
    DISPATCH_REQUESTED.swap(false, Ordering::AcqRel)
}

pub fn user_selectors() -> (u64, u64) {
    let cs = gdt::user_code_selector().0 as u64;
    let ss = gdt::user_data_selector().0 as u64;
    (cs, ss)
}

pub fn bootstrap_context_for_pid(pid: ProcessId) -> Option<UserBootstrapContext> {
    let sched = SCHEDULER.lock();
    let ctx = sched.cpu_context(pid)?;

    Some(UserBootstrapContext {
        rip: ctx.rip,
        rsp: ctx.rsp,
        rflags: ctx.rflags,
        cs: ctx.cs,
        ss: ctx.ss,
    })
}

/// Switch CR3 to the process's private PML4, if one has been allocated.
/// Silently skips (kernel PML4 stays active) when `page_table_phys == 0`.
pub fn switch_to_process_address_space(pid: ProcessId) {
    let phys = {
        let pm = PROCESS_MANAGER.lock();
        pm.get_process(pid).map(|p| p.page_table_phys).unwrap_or(0)
    };
    if phys != 0 {
        unsafe {
            memory::switch_address_space(PhysAddr::new(phys));
        }
    }
}

/// Dispatch currently scheduled user process, if any.
///
/// This makes Ring 3 handoff policy-driven by the scheduler rather than
/// command-flag driven.
pub fn dispatch_current_scheduled() {
    let pid = {
        let sched = SCHEDULER.lock();
        sched.current_tid()
    };

    let Some(pid) = pid else {
        return;
    };

    if pid == 0 {
        return;
    }

    let Some(ctx) = PROCESS_MANAGER.lock().full_context(pid) else {
        return;
    };

    if ctx.cs == 0 || ctx.ss == 0 {
        return;
    }

    // NOTE: do not log here.  This is the per-tick scheduler hot path; logging
    // every Ring 3 handoff floods the serial console (cooperative yield loops
    // dispatch thousands of times per second) and makes the system look hung.

    // Switch to the process's private address space, then resume it with a full
    // register restore (so a previously-preempted process resumes exactly).
    crate::kernel::smp::note_user_dispatch();
    switch_to_process_address_space(pid);
    // Per-thread CPU state: FPU/SSE/AVX registers + FS base (TLS).
    crate::kernel::thread::switch_in(pid);

    unsafe {
        resume_task(&ctx);
    }
}

/// Run the next ready process on this CPU, or idle until the timer dispatches one.
/// Noreturn — used after a CPU tears down the very process it was running (it must
/// not return to that dead context).
pub fn dispatch_or_idle() -> ! {
    let _ = crate::kernel::scheduler::schedule();
    dispatch_current_scheduled(); // noreturn if a process is ready
    // Nothing runnable right now — idle; the next timer tick will dispatch.
    crate::kernel::scheduler::idle_loop();
}

/// Enter Ring 3 by resetting the kernel stack to its top and then issuing
/// `iretq`.  Resetting RSP prevents abandoned interrupt-handler frames from
/// accumulating on the kernel stack across repeated Ring 3 entries.
///
/// # Safety
/// Caller must ensure `ctx.rip` and `ctx.rsp` point to valid mapped user
/// pages and selectors are valid Ring-3 descriptors.
#[cfg(target_arch = "x86_64")]
pub unsafe fn enter_ring3(ctx: &UserBootstrapContext) -> ! {
    let kstack_top = gdt::kernel_stack_top();
    asm!(
        // Reset kernel RSP to the top of the TSS privilege stack so that no
        // stale frames accumulate across successive Ring 3 entries.
        "mov rsp, {kst}",
        // Build iretq frame on the clean kernel stack.
        "push {ss}",
        "push {rsp_user}",
        "push {rflags}",
        "push {cs}",
        "push {rip}",
        "iretq",
        kst      = in(reg) kstack_top,
        ss       = in(reg) ctx.ss,
        rsp_user = in(reg) ctx.rsp,
        rflags   = in(reg) ctx.rflags,
        cs       = in(reg) ctx.cs,
        rip      = in(reg) ctx.rip,
        options(noreturn)
    );
}

/// aarch64: enter EL0 at `ctx.rip`/`ctx.rsp` with a clean register file.
#[cfg(target_arch = "aarch64")]
pub unsafe fn enter_ring3(ctx: &UserBootstrapContext) -> ! {
    let mut c = CpuContext::new();
    c.rip = ctx.rip;
    c.rsp = ctx.rsp;
    c.rflags = 0;
    c.cs = ctx.cs;
    c.ss = ctx.ss;
    unsafe { resume_task(&c) }
}

/// Start a process in user-mode if it is currently selected by scheduler.
///
/// This is intentionally explicit and not yet wired to automatic preemption.
pub fn start_user_process(pid: ProcessId) -> Result<(), &'static str> {
    let ctx = PROCESS_MANAGER.lock().full_context(pid).ok_or("process not found")?;
    if ctx.cs == 0 || ctx.ss == 0 {
        return Err("missing user segment selectors");
    }

    crate::serial_println!(
        "[usermode] Entering Ring 3: pid={}, rip=0x{:x}, rsp=0x{:x}",
        pid,
        ctx.rip,
        ctx.rsp
    );

    // Switch to the process's private address space.
    switch_to_process_address_space(pid);
    crate::kernel::thread::switch_in(pid);

    unsafe {
        resume_task(&ctx);
    }
}
