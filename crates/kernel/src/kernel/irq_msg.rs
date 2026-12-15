//! IRQ → message delivery for user-space drivers (R6).
//!
//! A Ring-3 driver subscribes to an IRQ line; the kernel IRQ handler bumps a
//! per-line event counter (`on_irq`); the driver blocks in `SYS_IRQ_WAIT` until the
//! counter advances past the value it last saw. This is the wakeup primitive a
//! user-space driver uses *instead of polling* — e.g. netd waiting on NIC-RX
//! interrupts to own the receive path. The mechanism is generic over IRQ lines;
//! today the timer (IRQ 0) is wired as a reliable event source, and real device
//! lines (NIC, ATA) are wired as those drivers move to user space.

use core::sync::atomic::{AtomicU64, Ordering};

use crate::kernel::scheduler::ProcessId;

pub const MAX_IRQ: usize = 24;

struct Line {
    /// Subscribed pid (0 = none). One subscriber per line (sufficient for the
    /// single-owner driver model).
    subscriber: AtomicU64,
    /// Monotonic event count, bumped by `on_irq` while a subscriber is registered.
    count: AtomicU64,
}

impl Line {
    const fn new() -> Self {
        Line { subscriber: AtomicU64::new(0), count: AtomicU64::new(0) }
    }
}

static LINES: [Line; MAX_IRQ] = [const { Line::new() }; MAX_IRQ];

/// Called from a kernel IRQ handler: record an event for `irq` if someone is
/// subscribed. Cheap (two relaxed atomics) and safe in interrupt context.
#[inline]
pub fn on_irq(irq: usize) {
    if irq < MAX_IRQ && LINES[irq].subscriber.load(Ordering::Relaxed) != 0 {
        LINES[irq].count.fetch_add(1, Ordering::Relaxed);
    }
}

/// Subscribe `pid` to `irq`; returns the current event count (the caller's baseline).
pub fn subscribe(pid: ProcessId, irq: usize) -> u64 {
    if irq >= MAX_IRQ {
        return 0;
    }
    LINES[irq].subscriber.store(pid, Ordering::Relaxed);
    LINES[irq].count.load(Ordering::Relaxed)
}

/// Current event count for `irq`.
pub fn count(irq: usize) -> u64 {
    if irq < MAX_IRQ {
        LINES[irq].count.load(Ordering::Relaxed)
    } else {
        0
    }
}

/// Drop any subscriptions held by a dying process.
pub fn release_process(pid: ProcessId) {
    for line in LINES.iter() {
        let _ = line.subscriber.compare_exchange(pid, 0, Ordering::Relaxed, Ordering::Relaxed);
    }
}
