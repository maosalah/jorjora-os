//! aarch64 counterpart of `kernel::interrupts` (mounted at that path by
//! `kernel/mod.rs`): the system tick, timer preemption and fault handling,
//! driven by `arm64::exceptions` instead of an IDT.
//!
//! The policy is the x86 module's, line for line where it matters — the tick
//! counters and their units, when a tick may preempt or dispatch, how lazily
//! backed user memory is resolved, and how a faulting user task is ended —
//! only the trap frame differs (`arm64::exceptions::TrapFrame`).

use core::sync::atomic::{AtomicU64, Ordering};

use crate::arm64::exceptions::TrapFrame;

pub const PIC_1_OFFSET: u8 = 32;
pub const PIC_2_OFFSET: u8 = PIC_1_OFFSET + 8;

/// System tick rate (the generic timer is programmed to it, see `init`).
pub const TIMER_FREQ_HZ: u64 = 100;

pub static TICKS: AtomicU64 = AtomicU64::new(0);

pub fn uptime_seconds() -> u64 {
    get_ticks() / TIMER_FREQ_HZ
}

pub fn get_ms() -> u64 {
    get_ticks() * (1000 / TIMER_FREQ_HZ)
}

pub fn ms_to_ticks(ms: u64) -> u64 {
    (ms * TIMER_FREQ_HZ + 999) / 1000
}

pub fn get_ticks() -> u64 {
    TICKS.load(Ordering::Relaxed)
}

/// Device interrupt sources the x86 side routes through the IDT. On aarch64
/// the NIC's PCI INTx is routed to its GIC SPI ([`route_device_irq`]); the
/// rest stay polled.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub enum InterruptIndex {
    Timer = PIC_1_OFFSET,
    Keyboard,
    Network = PIC_1_OFFSET + 11,
    Mouse = PIC_1_OFFSET + 12,
    AtaPrimary = PIC_1_OFFSET + 14,
    AtaSecondary,
}

/// Install the vectors, bring up the GIC and start the tick.
pub fn init() {
    crate::arm64::exceptions::init();
    crate::arm64::gic::init();
    crate::arm64::timer::init(TIMER_FREQ_HZ);
    crate::serial_println!(
        "[interrupts] aarch64: vectors + {} + generic timer (INTID {}) at {} Hz",
        crate::arm64::gic::name(),
        crate::arm64::platform::get().timer_virt,
        TIMER_FREQ_HZ
    );
    crate::arm64::pl061::init();
}

pub fn load_idt_ap() {}

pub fn has_isa_handler(_irq: u8) -> bool {
    false
}

/// Route a PCI function's INTx to its handler. `line` is what
/// `arm64::pci` wrote to the Interrupt Line register: the GIC SPI number
/// from the DTB's `interrupt-map` (0xff = none). INTx is level-triggered.
pub fn route_device_irq(line: u8, idx: InterruptIndex) -> bool {
    if line == 0xff || !crate::arm64::msi::enabled() {
        return false;
    }
    let handler: fn() = match idx {
        InterruptIndex::Network => network_irq,
        _ => return false,
    };
    crate::arm64::gic::register(32 + line as u32, false, "rtl8139 INTx", handler)
}

/// RTL8139 INTx (the x86 `network_interrupt_handler`'s body): ack the
/// card, then wake netd or drain RX without blocking.
fn network_irq() {
    let isr = crate::drivers::rtl8139::ack_irq();
    if isr & 0x01 != 0 {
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
}

pub fn unmask_irq(_irq: u8) {}

pub fn mask_irq(_irq: u8) {}

pub fn irq_eoi(_idx: InterruptIndex) {}

// ── Tick ────────────────────────────────────────────────────────────────────

/// The generic-timer IRQ (from `arm64::gic`), with the interrupted context.
/// Mirrors x86 `timer_interrupt_entry`.
pub fn timer_tick(frame: &mut TrapFrame, from_user: bool) {
    let now = TICKS.fetch_add(1, Ordering::Relaxed).saturating_add(1);
    crate::kernel::vdso::on_tick(now);
    super::timer::run_expired();
    super::spinlock::watchdog();
    crate::kernel::irq_msg::on_irq(0);
    crate::drivers::xhci::tick(now);

    if now % 500 == 0 && crate::kernel::klog::console_level() >= 7 {
        crate::serial_println!(
            "[hb] now={} cur={:?} cmd={}",
            now,
            super::scheduler::SCHEDULER.try_lock().map(|s| (s.current_pid().unwrap_or(0), s.ready_count())),
            crate::shell::command_active()
        );
        super::scheduler::heartbeat_report();
    }

    if crate::shell::command_active() {
        return;
    }

    if !from_user {
        // Kernel-mode tick: dispatch only when truly idle (no process's
        // address space active ⇒ not inside a syscall). See the x86 handler.
        super::scheduler::on_timer_tick(now);
        let in_user_syscall = {
            let (frame, _) = x86_64::registers::control::Cr3::read();
            super::process::PROCESS_MANAGER
                .lock()
                .pid_for_page_table(frame.start_address().as_u64())
                .map_or(false, |p| p != 0)
        };
        if !in_user_syscall {
            crate::arm64::pl061::on_tick();
            let _ = super::scheduler::process_kill_requests();
            let _ = super::scheduler::schedule();
            super::usermode::dispatch_current_scheduled();
        }
        return;
    }

    crate::arm64::pl061::on_tick();
    if super::scheduler::process_kill_requests() {
        super::usermode::dispatch_or_idle();
    }

    let running = match super::usermode::current_user_tid() {
        Some((t, _)) if t != 0 => t,
        _ => return,
    };
    super::process::PROCESS_MANAGER.lock().save_full_context(running, frame.to_context());

    super::scheduler::on_timer_tick(now);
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
    frame.load_context(&next_ctx);
}

// ── Faults ──────────────────────────────────────────────────────────────────

fn current_fault_pid() -> u64 {
    super::usermode::current_user_pid_by_cr3().unwrap_or(0)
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

/// A non-memory fault from EL0 (undefined instruction, misalignment, `brk`,
/// ...): end the task with `status`.
pub fn user_fault(frame: &TrapFrame, what: &str, esr: u64, status: i32) -> ! {
    let pid = current_fault_pid();
    super::memory::switch_to_kernel_address_space();
    crate::serial_println!("[fault] user {}: pid={} pc=0x{:x} esr={:#x}", what, pid, frame.elr, esr);
    finish_user_fault(pid, status);
}

/// Data/instruction abort from EL0. `write`/`present` as the x86 #PF error
/// code bits (W/R and P) — present = a permission fault on a valid entry.
pub fn user_page_fault(frame: &TrapFrame, addr: u64, write: bool, present: bool) {
    let cr3 = x86_64::registers::control::Cr3::read().0.start_address();
    use super::memory::{oom::OomAction, FaultOutcome};
    match super::memory::handle_user_fault(cr3, addr, write, present) {
        FaultOutcome::Handled => return,
        FaultOutcome::NotHandled => {}
        FaultOutcome::OutOfMemory => match super::memory::oom::recover(cr3) {
            OomAction::Retry => return,
            OomAction::KillFaulting => {
                let pid = current_fault_pid();
                crate::serial_println!("[oom] killing pid={} (out of memory at addr={:#x})", pid, addr);
                finish_user_fault(pid, -9);
            }
        },
        FaultOutcome::LimitExceeded => {
            let pid = current_fault_pid();
            crate::serial_println!("[mem] pid={} exceeded its memory limit at addr={:#x} — killed", pid, addr);
            finish_user_fault(pid, -12);
        }
    }
    let pid = current_fault_pid();
    crate::serial_println!(
        "[fault] user page fault: pid={} addr={:#x} pc=0x{:x} sp=0x{:x} lr=0x{:x} write={} present={}",
        pid, addr, frame.elr, frame.sp_el0, frame.x[30], write, present
    );
    if super::memory::protection::is_guard_fault(pid, x86_64::VirtAddr::new_truncate(addr)) {
        crate::serial_println!("[fault] GUARD PAGE hit: pid={} addr={:#x} — buffer/stack overflow", pid, addr);
    }
    super::memory::switch_to_kernel_address_space();
    finish_user_fault(pid, -14);
}

/// Data abort at EL1. Kernel code touching lazily-backed user memory (a
/// syscall copy) resolves it with bounded locking; anything else is a bug.
pub fn kernel_page_fault(frame: &mut TrapFrame, addr: u64, write: bool, esr: u64) {
    if addr < 0x0000_8000_0000_0000 {
        let cr3 = x86_64::registers::control::Cr3::read().0.start_address();
        if super::memory::kernel_prefault(cr3, addr, write) {
            return;
        }
        // The page vanished under a validated syscall copy (a sibling thread
        // unmapped it): fail the copy with EFAULT, don't panic.
        if let Some(fixup) = super::memory::user_copy_fixup(frame.elr) {
            frame.elr = fixup;
            return;
        }
    }
    panic!(
        "PAGE FAULT (EL1)\nAddress: {:#x} write={} esr={:#x}\npc={:#x} lr={:#x} sp_el0={:#x}",
        addr, write, esr, frame.elr, frame.x[30], frame.sp_el0
    );
}
