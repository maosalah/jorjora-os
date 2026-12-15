//! EL1 virtual generic timer: programs the system tick (the virtual-timer
//! PPI from the DTB's `/timer`, 27 on QEMU `virt`). The tick count and
//! everything driven by it live in `kernel::interrupts`.

use core::arch::asm;
use core::sync::atomic::{AtomicU64, Ordering};

static PERIOD: AtomicU64 = AtomicU64::new(0);

/// Next tick's absolute counter deadline. Programming CVAL from the previous
/// deadline (not TVAL from "now") keeps the tick from drifting by the IRQ
/// latency, so HZ really is HZ.
static DEADLINE: AtomicU64 = AtomicU64::new(0);

fn arm(deadline: u64) {
    DEADLINE.store(deadline, Ordering::Relaxed);
    unsafe {
        asm!("msr cntv_cval_el0, {}", in(reg) deadline, options(nomem, nostack));
        asm!("msr cntv_ctl_el0, {}", in(reg) 1u64, options(nomem, nostack));
    }
}

/// Start a periodic tick at `hz`.
pub fn init(hz: u64) {
    let period = super::cpu::counter_freq() / hz;
    PERIOD.store(period, Ordering::Relaxed);
    super::gic::enable(super::platform::get().timer_virt, false);
    arm(super::cpu::counter() + period);
}

/// Re-arm for the next tick (call from the timer IRQ).
pub fn on_tick() {
    let period = PERIOD.load(Ordering::Relaxed);
    let mut next = DEADLINE.load(Ordering::Relaxed) + period;
    // Fell behind by more than a tick (e.g. the vCPU was descheduled): skip
    // ahead instead of firing a burst of catch-up interrupts.
    let now = super::cpu::counter();
    if next <= now {
        next = now + period;
    }
    arm(next);
}
