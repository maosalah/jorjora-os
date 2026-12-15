//! Clocksource, LAPIC-timer calibration and one-shot kernel timers.
//!
//! * **Calibration** ([`init`], BSP, once): the TSC and the local-APIC timer are
//!   both measured against PIT channel 2 (gated by port 0x61, so the PIT channel
//!   0 scheduler tick keeps running undisturbed). The best of several 10 ms
//!   windows is kept. If the PIT gate never opens (no PIT), the HPET main
//!   counter — when ACPI reported one — is used as the reference instead.
//! * **Monotonic clock** ([`now_ns`]): TSC-based nanoseconds since calibration,
//!   made monotonic across CPUs with a global high-water mark (TSCs of different
//!   CPUs may be skewed slightly). Falls back to the 100 Hz tick before
//!   calibration.
//! * **LAPIC timer**: [`lapic_periodic_count`] gives the initial count for a
//!   [`crate::kernel::interrupts::TIMER_FREQ_HZ`] periodic tick on every AP (all
//!   LAPIC timers share the bus clock); the BSP — whose scheduler tick is the PIT
//!   through the IO-APIC — uses its LAPIC timer in **one-shot** mode purely for
//!   sub-tick deadlines.
//! * **Timer heap** ([`add`], [`run_expired`]): a min-heap of one-shot deadlines
//!   (ns). It is drained from every CPU's timer tick and from the BSP's one-shot
//!   LAPIC interrupt, which is re-armed for the earliest deadline whenever that
//!   falls before the next tick — so a 1 ms `nanosleep` or futex timeout really
//!   wakes after ~1 ms instead of the next 10 ms tick. Cancellation is lazy:
//!   each action carries a sequence number its consumer re-validates.

use alloc::collections::BinaryHeap;
use core::cmp::Ordering as CmpOrdering;
use core::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use spin::Mutex;
use x86_64::instructions::port::Port;

const PIT_HZ: u64 = 1_193_182;
/// Calibration window (ms) and number of windows (best = fewest TSC cycles,
/// i.e. least interference from the emulator / SMIs).
const CAL_MS: u64 = 10;
const CAL_ROUNDS: usize = 3;

static TSC_HZ: AtomicU64 = AtomicU64::new(0);
static TSC_BASE: AtomicU64 = AtomicU64::new(0);
/// Tick count at calibration, so `now_ns` continues from the tick clock.
static BASE_NS: AtomicU64 = AtomicU64::new(0);
/// LAPIC timer counts per millisecond at divide-by-16.
static LAPIC_PER_MS: AtomicU32 = AtomicU32::new(0);
static CALIBRATED: AtomicBool = AtomicBool::new(false);
/// Monotonic high-water mark across CPUs.
static LAST_NS: AtomicU64 = AtomicU64::new(0);
/// Reference used for calibration (0 = none, 1 = PIT ch2, 2 = HPET).
static CAL_SOURCE: AtomicU32 = AtomicU32::new(0);

#[cfg(target_arch = "x86_64")]
#[inline]
pub fn rdtsc() -> u64 {
    let lo: u32;
    let hi: u32;
    unsafe {
        core::arch::asm!("rdtsc", out("eax") lo, out("edx") hi, options(nomem, nostack, preserves_flags));
    }
    ((hi as u64) << 32) | lo as u64
}

pub fn is_calibrated() -> bool {
    CALIBRATED.load(Ordering::Relaxed)
}

/// TSC frequency in Hz (0 before calibration).
pub fn tsc_hz() -> u64 {
    TSC_HZ.load(Ordering::Relaxed)
}

/// Milliseconds between two TSC readings (0 before calibration).
#[inline]
pub fn tsc_delta_ms(from: u64, to: u64) -> u64 {
    let hz = TSC_HZ.load(Ordering::Relaxed);
    if hz == 0 || to <= from {
        return 0;
    }
    (to - from) / (hz / 1000).max(1)
}

/// Monotonic nanoseconds since boot. TSC-based (sub-µs resolution) once
/// calibrated; tick-based (10 ms) before.
pub fn now_ns() -> u64 {
    let hz = TSC_HZ.load(Ordering::Relaxed);
    if hz == 0 {
        return crate::kernel::interrupts::get_ticks()
            .saturating_mul(1_000_000_000 / crate::kernel::interrupts::TIMER_FREQ_HZ);
    }
    let base = TSC_BASE.load(Ordering::Relaxed);
    let t = rdtsc().saturating_sub(base);
    let ns = BASE_NS.load(Ordering::Relaxed) + ((t as u128 * 1_000_000_000u128) / hz as u128) as u64;
    // Never go backwards, even if this CPU's TSC lags another's slightly.
    let prev = LAST_NS.fetch_max(ns, Ordering::Relaxed);
    if prev > ns { prev } else { ns }
}

/// Initial count (divide 16) for a periodic LAPIC tick at `TIMER_FREQ_HZ`, or
/// `None` before calibration.
pub fn lapic_periodic_count() -> Option<u32> {
    let per_ms = LAPIC_PER_MS.load(Ordering::Relaxed);
    if per_ms == 0 {
        return None;
    }
    let period_ms = 1000 / crate::kernel::interrupts::TIMER_FREQ_HZ as u32;
    Some(per_ms.saturating_mul(period_ms).max(1))
}

// ── PIT channel 2 / HPET references ─────────────────────────────────────────

#[cfg(target_arch = "x86_64")]
/// Busy-wait `ms` milliseconds on PIT channel 2 (mode 0, gate via port 0x61),
/// calling nothing in between. Returns false if the channel never finished
/// (no PIT).
fn pit_ch2_wait(ms: u64) -> bool {
    let count = (PIT_HZ * ms / 1000).min(0xFFFF) as u16;
    unsafe {
        let mut p61: Port<u8> = Port::new(0x61);
        let mut cmd: Port<u8> = Port::new(0x43);
        let mut ch2: Port<u8> = Port::new(0x42);
        // Gate low, speaker off.
        let v = p61.read();
        p61.write((v & !0x03) | 0x00);
        // Channel 2, lobyte/hibyte, mode 0 (interrupt on terminal count), binary.
        cmd.write(0b1011_0000);
        ch2.write((count & 0xFF) as u8);
        ch2.write((count >> 8) as u8);
        // Raise the gate: counting starts.
        let v = p61.read();
        p61.write((v & !0x02) | 0x01);
        // OUT2 (bit 5) goes high at terminal count.
        for _ in 0..50_000_000u64 {
            if p61.read() & 0x20 != 0 {
                let v = p61.read();
                p61.write(v & !0x01);
                return true;
            }
        }
        let v = p61.read();
        p61.write(v & !0x01);
    }
    false
}

#[cfg(target_arch = "x86_64")]
/// Busy-wait `ms` on the HPET main counter (enabling it if needed).
fn hpet_wait(ms: u64) -> bool {
    let Some(base) = crate::kernel::acpi::info().and_then(|i| i.hpet_address) else {
        return false;
    };
    let Some(v) = crate::drivers::blockdev::map_mmio(base, 0x400) else {
        return false;
    };
    unsafe {
        let cap = core::ptr::read_volatile(v as *const u64);
        let period_fs = cap >> 32; // femtoseconds per counter tick
        if period_fs == 0 || period_fs > 100_000_000 {
            return false;
        }
        let cfg = (v + 0x10) as *mut u64;
        core::ptr::write_volatile(cfg, core::ptr::read_volatile(cfg) | 1); // ENABLE_CNF
        let ctr = (v + 0xF0) as *const u64;
        let ticks = ms * 1_000_000_000_000 / period_fs;
        let start = core::ptr::read_volatile(ctr);
        for _ in 0..100_000_000u64 {
            if core::ptr::read_volatile(ctr).wrapping_sub(start) >= ticks {
                return true;
            }
        }
    }
    false
}

#[cfg(target_arch = "x86_64")]
/// Measure TSC cycles and LAPIC counts over one reference window.
fn measure(ms: u64, use_hpet: bool) -> Option<(u64, u32)> {
    let lapic = crate::kernel::apic::is_enabled();
    if lapic {
        crate::kernel::apic::timer_start_oneshot_raw(u32::MAX, true);
    }
    let t0 = rdtsc();
    let ok = if use_hpet { hpet_wait(ms) } else { pit_ch2_wait(ms) };
    let t1 = rdtsc();
    let cur = if lapic { crate::kernel::apic::timer_current() } else { u32::MAX };
    if lapic {
        crate::kernel::apic::timer_stop();
    }
    if !ok {
        return None;
    }
    Some((t1 - t0, u32::MAX - cur))
}

/// aarch64: the "TSC" is the generic timer's virtual counter (CNTVCT_EL0),
/// whose frequency the firmware/hypervisor publishes in CNTFRQ_EL0.
#[cfg(target_arch = "aarch64")]
#[inline]
pub fn rdtsc() -> u64 {
    let v: u64;
    unsafe { core::arch::asm!("isb", "mrs {}, cntvct_el0", out(reg) v, options(nomem, nostack, preserves_flags)) };
    v
}

/// aarch64: nothing to calibrate — CNTFRQ_EL0 is the counter frequency.
/// There is no LAPIC one-shot, so `arm_earliest` leaves expiry to the tick.
#[cfg(target_arch = "aarch64")]
pub fn init() {
    let hz: u64;
    unsafe { core::arch::asm!("mrs {}, cntfrq_el0", out(reg) hz, options(nomem, nostack)) };
    let tick_ns = crate::kernel::interrupts::get_ticks()
        .saturating_mul(1_000_000_000 / crate::kernel::interrupts::TIMER_FREQ_HZ);
    BASE_NS.store(tick_ns, Ordering::SeqCst);
    TSC_BASE.store(rdtsc(), Ordering::SeqCst);
    TSC_HZ.store(hz, Ordering::SeqCst);
    CAL_SOURCE.store(3, Ordering::SeqCst);
    CALIBRATED.store(true, Ordering::SeqCst);
    crate::serial_println!("[timer] generic timer counter at {}.{:03} MHz", hz / 1_000_000, (hz / 1000) % 1000);
}

/// Calibrate the TSC and LAPIC timer (BSP, once, after ACPI + APIC init).
#[cfg(target_arch = "x86_64")]
pub fn init() {
    if CALIBRATED.load(Ordering::Relaxed) {
        return;
    }
    let mut best: Option<(u64, u32)> = None;
    let mut source = 1;
    x86_64::instructions::interrupts::without_interrupts(|| {
        for _ in 0..CAL_ROUNDS {
            if let Some(m) = measure(CAL_MS, false) {
                if best.map_or(true, |b| m.0 < b.0) {
                    best = Some(m);
                }
            }
        }
        if best.is_none() {
            source = 2;
            for _ in 0..CAL_ROUNDS {
                if let Some(m) = measure(CAL_MS, true) {
                    if best.map_or(true, |b| m.0 < b.0) {
                        best = Some(m);
                    }
                }
            }
        }
    });
    let Some((tsc_cycles, lapic_counts)) = best else {
        crate::serial_println!("[timer] calibration FAILED (no PIT ch2 / HPET); tick clock only");
        return;
    };
    let hz = tsc_cycles * 1000 / CAL_MS;
    let lapic_per_ms = (lapic_counts as u64 / CAL_MS) as u32;
    // Continue the clock from the current tick time so `now_ns` never jumps back.
    let tick_ns = crate::kernel::interrupts::get_ticks()
        .saturating_mul(1_000_000_000 / crate::kernel::interrupts::TIMER_FREQ_HZ);
    BASE_NS.store(tick_ns, Ordering::SeqCst);
    TSC_BASE.store(rdtsc(), Ordering::SeqCst);
    TSC_HZ.store(hz, Ordering::SeqCst);
    if crate::kernel::apic::is_enabled() && lapic_per_ms > 0 {
        LAPIC_PER_MS.store(lapic_per_ms, Ordering::SeqCst);
    }
    CAL_SOURCE.store(source, Ordering::SeqCst);
    CALIBRATED.store(true, Ordering::SeqCst);
    let invariant = {
        let r = core::arch::x86_64::__cpuid(0x8000_0007);
        r.edx & (1 << 8) != 0
    };
    crate::serial_println!(
        "[timer] calibrated vs {}: TSC {}.{:03} MHz (invariant={}), LAPIC {} counts/ms (div16) -> {} per {} Hz tick",
        if source == 1 { "PIT ch2" } else { "HPET" },
        hz / 1_000_000,
        (hz / 1000) % 1000,
        invariant,
        lapic_per_ms,
        lapic_periodic_count().unwrap_or(0),
        crate::kernel::interrupts::TIMER_FREQ_HZ
    );
}

// ── Timer heap ──────────────────────────────────────────────────────────────

/// What an expired timer does. Consumers re-validate `seq` (lazy cancellation).
#[derive(Clone, Copy, Debug)]
pub enum TimerAction {
    /// Time out task `tid`'s wait-queue wait number `seq` (see `waitq`).
    WaitTimeout { tid: u64, seq: u64 },
}

struct Entry {
    deadline: u64,
    id: u64,
    action: TimerAction,
}

impl PartialEq for Entry {
    fn eq(&self, o: &Self) -> bool {
        self.deadline == o.deadline && self.id == o.id
    }
}
impl Eq for Entry {}
impl PartialOrd for Entry {
    fn partial_cmp(&self, o: &Self) -> Option<CmpOrdering> {
        Some(self.cmp(o))
    }
}
impl Ord for Entry {
    // Reversed: BinaryHeap is a max-heap, we want the earliest deadline on top.
    fn cmp(&self, o: &Self) -> CmpOrdering {
        o.deadline.cmp(&self.deadline).then_with(|| o.id.cmp(&self.id))
    }
}

static HEAP: Mutex<BinaryHeap<Entry>> = Mutex::new(BinaryHeap::new());
static NEXT_ID: AtomicU64 = AtomicU64::new(1);
/// Earliest pending deadline (u64::MAX = none): lets the tick path skip the
/// heap lock entirely in the common case.
static EARLIEST: AtomicU64 = AtomicU64::new(u64::MAX);
static FIRED: AtomicU64 = AtomicU64::new(0);
/// Sum / max of (fire time − deadline), ns: how late timers are serviced.
static LATE_SUM_NS: AtomicU64 = AtomicU64::new(0);
static LATE_MAX_NS: AtomicU64 = AtomicU64::new(0);
static ONESHOT_IRQS: AtomicU64 = AtomicU64::new(0);
/// Deadline the BSP's one-shot is currently armed for (u64::MAX = not armed).
static ARMED_FOR: AtomicU64 = AtomicU64::new(u64::MAX);

/// Arm a one-shot timer at absolute `deadline_ns` ([`now_ns`] clock).
pub fn add(deadline_ns: u64, action: TimerAction) -> u64 {
    let id = NEXT_ID.fetch_add(1, Ordering::Relaxed);
    let new_min = x86_64::instructions::interrupts::without_interrupts(|| {
        let mut h = HEAP.lock();
        h.push(Entry { deadline: deadline_ns, id, action });
        let min = h.peek().map_or(u64::MAX, |e| e.deadline);
        EARLIEST.store(min, Ordering::Release);
        min == deadline_ns
    });
    if new_min {
        arm_earliest();
    }
    id
}

/// (timers fired, kick-vector interrupts taken, pending, avg lateness ns, max lateness ns).
pub fn stats() -> (u64, u64, usize, u64, u64) {
    let pending = x86_64::instructions::interrupts::without_interrupts(|| HEAP.lock().len());
    let fired = FIRED.load(Ordering::Relaxed);
    (
        fired,
        ONESHOT_IRQS.load(Ordering::Relaxed),
        pending,
        LATE_SUM_NS.load(Ordering::Relaxed) / fired.max(1),
        LATE_MAX_NS.load(Ordering::Relaxed),
    )
}

/// Run every expired timer's action. Called from each CPU's timer tick and from
/// the BSP's one-shot interrupt. The caller must hold no scheduler lock.
pub fn run_expired() {
    let now = now_ns();
    if EARLIEST.load(Ordering::Acquire) > now {
        return;
    }
    let mut due: [Option<TimerAction>; 32] = [None; 32];
    let mut late_sum = 0u64;
    let mut late_max = 0u64;
    let mut n = 0;
    loop {
        let more = x86_64::instructions::interrupts::without_interrupts(|| {
            let mut h = HEAP.lock();
            while n < due.len() {
                match h.peek() {
                    Some(e) if e.deadline <= now => {
                        let late = now - e.deadline;
                        late_sum += late;
                        late_max = late_max.max(late);
                        due[n] = h.pop().map(|e| e.action);
                        n += 1;
                    }
                    _ => break,
                }
            }
            EARLIEST.store(h.peek().map_or(u64::MAX, |e| e.deadline), Ordering::Release);
            n == due.len()
        });
        for a in due.iter_mut().take(n) {
            if let Some(action) = a.take() {
                FIRED.fetch_add(1, Ordering::Relaxed);
                match action {
                    TimerAction::WaitTimeout { tid, seq } => crate::kernel::waitq::on_timeout(tid, seq),
                }
            }
        }
        n = 0;
        if !more {
            break;
        }
    }
    LATE_SUM_NS.fetch_add(late_sum, Ordering::Relaxed);
    LATE_MAX_NS.fetch_max(late_max, Ordering::Relaxed);
    arm_earliest();
}

/// Make sure the earliest deadline is serviced on time: if it falls before the
/// next periodic tick, program the BSP's LAPIC one-shot (from the BSP) or kick
/// the BSP with an IPI (from an AP), whose handler re-arms it.
pub fn arm_earliest() {
    let earliest = EARLIEST.load(Ordering::Acquire);
    if earliest == u64::MAX {
        return;
    }
    let per_ms = LAPIC_PER_MS.load(Ordering::Relaxed);
    if per_ms == 0 || !crate::kernel::apic::is_enabled() {
        return; // no one-shot: the 100 Hz tick services it
    }
    let now = now_ns();
    let tick_ns = 1_000_000_000 / crate::kernel::interrupts::TIMER_FREQ_HZ;
    let delta = earliest.saturating_sub(now);
    if delta >= tick_ns {
        return;
    }
    if crate::kernel::smp::cpu_index() == 0 {
        // counts = delta_ns * per_ms / 1e6, at least 1.
        let counts = ((delta as u128 * per_ms as u128) / 1_000_000u128).max(1).min(u32::MAX as u128) as u32;
        ARMED_FOR.store(earliest, Ordering::Release);
        crate::kernel::apic::timer_start_oneshot_raw(counts, false);
    } else if ARMED_FOR.load(Ordering::Acquire) > earliest {
        // The BSP's one-shot isn't covering this deadline yet: ask it to arm.
        crate::kernel::smp::kick_cpu(0);
    }
}

/// Kick-vector interrupt body (any CPU): the BSP's one-shot LAPIC timer, a
/// timer-arm request from an AP, or a reschedule IPI.
pub fn on_oneshot() {
    ONESHOT_IRQS.fetch_add(1, Ordering::Relaxed);
    if crate::kernel::smp::cpu_index() == 0 {
        // Whatever we were armed for is due (or this is a re-arm request).
        ARMED_FOR.store(u64::MAX, Ordering::Release);
    }
    run_expired();
    // `run_expired` returns early when nothing is due yet — but a kick from an
    // AP that just added a near deadline is exactly that case: (re)arm the
    // BSP's one-shot for the earliest pending deadline.
    arm_earliest();
}
