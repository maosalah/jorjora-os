//! Owner-tracking spinlock with deadlock diagnostics (P1 "deadlock diagnostics").
//!
//! [`TrackedMutex`] is a drop-in replacement for `spin::Mutex` for the kernel's
//! hot global locks (`SCHEDULER`, `PROCESS_MANAGER`, the wait-queue table). On
//! top of a plain test-and-test-and-set spinlock it records
//!
//! * the **owner CPU** (logical index) and the **acquire site** (`#[track_caller]`
//!   source location) of the current holder, and
//! * the TSC at which it was acquired.
//!
//! From that it diagnoses, without any lock of its own:
//!
//! * **Self-deadlock** — a CPU spinning on a lock that it already holds (e.g. an
//!   interrupt handler re-taking a lock its interrupted context holds). This can
//!   never resolve, so it panics with both sites (the panic path is lock-free).
//! * **Long spins** — a waiter spinning longer than [`SPIN_WARN_MS`] logs who
//!   holds the lock, where it was taken, and for how long (once per episode).
//! * **Long holds** — the [`watchdog`] (run from the BSP timer tick) logs any
//!   registered lock held longer than [`HOLD_WARN_MS`], once per episode; a guard
//!   that is released after more than [`HOLD_WARN_MS`] logs its site too.
//! * **IRQ-unsafe acquisition** — taking a lock that interrupt handlers also take
//!   with interrupts enabled (a latent self-deadlock) is logged once per lock.
//!
//! The thresholds are generous because under QEMU/TCG a vCPU thread can be
//! descheduled by the host for ~100 ms while holding a lock.
//!
//! Timing uses the calibrated TSC ([`crate::kernel::timer`]); before calibration
//! the time-based checks are inert (spin/self-deadlock detection still works).

use core::cell::UnsafeCell;
use core::ops::{Deref, DerefMut};
use core::panic::Location;
use core::sync::atomic::{AtomicBool, AtomicPtr, AtomicU32, AtomicU64, AtomicUsize, Ordering};

/// A waiter spinning longer than this logs the holder (once per episode).
pub const SPIN_WARN_MS: u64 = 500;
/// The watchdog logs a lock held longer than this (once per episode).
pub const HOLD_WARN_MS: u64 = 250;

const NO_OWNER: u32 = u32::MAX;

/// The lock word + diagnostics, separate from the data so the watchdog registry
/// can hold untyped pointers to it.
pub struct RawTracked {
    name: &'static str,
    locked: AtomicBool,
    owner: AtomicU32,
    /// `&'static Location` of the holder's acquire site (0 = none).
    site: AtomicUsize,
    /// TSC at acquisition.
    since: AtomicU64,
    /// `since` value of the last episode the watchdog / a spinner reported.
    reported: AtomicU64,
    registered: AtomicBool,
    irq_unsafe_warned: AtomicBool,
    /// True for locks that interrupt handlers take (warn on IF=1 acquisition).
    irq_shared: bool,
    acquisitions: AtomicU64,
    contended: AtomicU64,
}

/// Registered locks scanned by [`watchdog`]. Only `'static` locks register.
const MAX_REGISTERED: usize = 16;
static REGISTRY: [AtomicPtr<RawTracked>; MAX_REGISTERED] =
    [const { AtomicPtr::new(core::ptr::null_mut()) }; MAX_REGISTERED];

#[inline]
fn this_cpu() -> u32 {
    crate::kernel::smp::cpu_index() as u32
}

#[inline]
fn tsc() -> u64 {
    crate::kernel::timer::rdtsc()
}

fn site_str(p: usize) -> (&'static str, u32) {
    if p == 0 {
        ("?", 0)
    } else {
        let l: &'static Location<'static> = unsafe { &*(p as *const Location<'static>) };
        (l.file(), l.line())
    }
}

impl RawTracked {
    const fn new(name: &'static str, irq_shared: bool) -> Self {
        RawTracked {
            name,
            locked: AtomicBool::new(false),
            owner: AtomicU32::new(NO_OWNER),
            site: AtomicUsize::new(0),
            since: AtomicU64::new(0),
            reported: AtomicU64::new(0),
            registered: AtomicBool::new(false),
            irq_unsafe_warned: AtomicBool::new(false),
            irq_shared,
            acquisitions: AtomicU64::new(0),
            contended: AtomicU64::new(0),
        }
    }

    fn register(&self) {
        if self.registered.swap(true, Ordering::Relaxed) {
            return;
        }
        let me = self as *const RawTracked as *mut RawTracked;
        for slot in REGISTRY.iter() {
            if slot
                .compare_exchange(core::ptr::null_mut(), me, Ordering::AcqRel, Ordering::Relaxed)
                .is_ok()
            {
                return;
            }
        }
    }

    #[inline]
    fn try_acquire(&self, site: &'static Location<'static>) -> bool {
        if self
            .locked
            .compare_exchange_weak(false, true, Ordering::Acquire, Ordering::Relaxed)
            .is_ok()
        {
            self.owner.store(this_cpu(), Ordering::Relaxed);
            self.site.store(site as *const _ as usize, Ordering::Relaxed);
            self.since.store(tsc(), Ordering::Relaxed);
            self.acquisitions.fetch_add(1, Ordering::Relaxed);
            true
        } else {
            false
        }
    }

    fn check_irq_safety(&self, site: &'static Location<'static>) {
        if self.irq_shared
            && x86_64::instructions::interrupts::are_enabled()
            && crate::kernel::timer::is_calibrated()
            && !self.irq_unsafe_warned.swap(true, Ordering::Relaxed)
        {
            crate::serial_println!(
                "[lockdep] WARN: '{}' (taken by IRQ handlers) acquired with interrupts ENABLED at {}:{} — latent self-deadlock",
                self.name, site.file(), site.line()
            );
        }
    }

    fn acquire(&self, site: &'static Location<'static>) {
        self.check_irq_safety(site);
        if self.try_acquire(site) {
            return;
        }
        self.contended.fetch_add(1, Ordering::Relaxed);
        let me = this_cpu();
        let start = tsc();
        let mut spins: u64 = 0;
        loop {
            while self.locked.load(Ordering::Relaxed) {
                core::hint::spin_loop();
                spins += 1;
                if spins & 0xFFFF == 0 {
                    self.diagnose_spin(me, start, site);
                }
            }
            if self.try_acquire(site) {
                return;
            }
        }
    }

    #[cold]
    fn diagnose_spin(&self, me: u32, start: u64, site: &'static Location<'static>) {
        let owner = self.owner.load(Ordering::Relaxed);
        if owner == me && self.locked.load(Ordering::Relaxed) {
            let (f, l) = site_str(self.site.load(Ordering::Relaxed));
            panic!(
                "[lockdep] SELF-DEADLOCK: cpu{} re-acquiring '{}' at {}:{} while holding it (taken at {}:{})",
                me, self.name, site.file(), site.line(), f, l
            );
        }
        let waited_ms = crate::kernel::timer::tsc_delta_ms(start, tsc());
        if waited_ms < SPIN_WARN_MS {
            return;
        }
        let since = self.since.load(Ordering::Relaxed);
        if self.reported.swap(since, Ordering::Relaxed) == since {
            return; // this hold episode was already reported
        }
        let (f, l) = site_str(self.site.load(Ordering::Relaxed));
        crate::serial_println!(
            "[lockdep] cpu{} spinning {} ms on '{}' at {}:{}; held by cpu{} since {} ms, taken at {}:{}",
            me, waited_ms, self.name, site.file(), site.line(),
            owner as i32, crate::kernel::timer::tsc_delta_ms(since, tsc()), f, l
        );
    }

    #[inline]
    fn release(&self) {
        let since = self.since.load(Ordering::Relaxed);
        let held = crate::kernel::timer::tsc_delta_ms(since, tsc());
        if held >= HOLD_WARN_MS && self.reported.swap(since, Ordering::Relaxed) != since {
            let (f, l) = site_str(self.site.load(Ordering::Relaxed));
            crate::serial_println!("[lockdep] '{}' was held {} ms (taken at {}:{})", self.name, held, f, l);
        }
        self.owner.store(NO_OWNER, Ordering::Relaxed);
        self.site.store(0, Ordering::Relaxed);
        self.locked.store(false, Ordering::Release);
    }
}

/// Spinlock with owner/site tracking. API-compatible with the subset of
/// `spin::Mutex` the kernel uses (`lock`, `try_lock`, `is_locked`).
pub struct TrackedMutex<T: ?Sized> {
    raw: RawTracked,
    data: UnsafeCell<T>,
}

unsafe impl<T: ?Sized + Send> Sync for TrackedMutex<T> {}
unsafe impl<T: ?Sized + Send> Send for TrackedMutex<T> {}

impl<T> TrackedMutex<T> {
    /// `irq_shared`: interrupt handlers take this lock too, so acquiring it with
    /// interrupts enabled is reported.
    pub const fn new(name: &'static str, irq_shared: bool, value: T) -> Self {
        TrackedMutex { raw: RawTracked::new(name, irq_shared), data: UnsafeCell::new(value) }
    }
}

impl<T: ?Sized> TrackedMutex<T> {
    #[track_caller]
    #[inline]
    pub fn lock(&self) -> TrackedGuard<'_, T> {
        let site = Location::caller();
        self.raw.register();
        self.raw.acquire(site);
        TrackedGuard { lock: self }
    }

    #[track_caller]
    #[inline]
    pub fn try_lock(&self) -> Option<TrackedGuard<'_, T>> {
        let site = Location::caller();
        if self.raw.try_acquire(site) {
            Some(TrackedGuard { lock: self })
        } else {
            None
        }
    }

    pub fn is_locked(&self) -> bool {
        self.raw.locked.load(Ordering::Relaxed)
    }

    /// True if THIS CPU holds the lock (a call that would take it again would
    /// self-deadlock — callers use this to defer work instead).
    pub fn held_by_this_cpu(&self) -> bool {
        self.is_locked() && self.raw.owner.load(Ordering::Relaxed) == this_cpu()
    }

    /// (acquisitions, contended acquisitions) since boot.
    pub fn stats(&self) -> (u64, u64) {
        (self.raw.acquisitions.load(Ordering::Relaxed), self.raw.contended.load(Ordering::Relaxed))
    }
}

pub struct TrackedGuard<'a, T: ?Sized> {
    lock: &'a TrackedMutex<T>,
}

impl<T: ?Sized> Deref for TrackedGuard<'_, T> {
    type Target = T;
    fn deref(&self) -> &T {
        unsafe { &*self.lock.data.get() }
    }
}

impl<T: ?Sized> DerefMut for TrackedGuard<'_, T> {
    fn deref_mut(&mut self) -> &mut T {
        unsafe { &mut *self.lock.data.get() }
    }
}

impl<T: ?Sized> Drop for TrackedGuard<'_, T> {
    fn drop(&mut self) {
        self.lock.raw.release();
    }
}

/// Lock watchdog — call periodically (BSP timer tick). Logs every registered
/// lock that has been held longer than [`HOLD_WARN_MS`], once per hold episode.
/// Lock-free: only reads the atomics.
pub fn watchdog() {
    if !crate::kernel::timer::is_calibrated() {
        return;
    }
    let now = tsc();
    for slot in REGISTRY.iter() {
        let p = slot.load(Ordering::Acquire);
        if p.is_null() {
            continue;
        }
        let l = unsafe { &*p };
        if !l.locked.load(Ordering::Relaxed) {
            continue;
        }
        let since = l.since.load(Ordering::Relaxed);
        let held = crate::kernel::timer::tsc_delta_ms(since, now);
        if held < HOLD_WARN_MS || l.reported.load(Ordering::Relaxed) == since {
            continue;
        }
        if l.reported.swap(since, Ordering::Relaxed) == since {
            continue;
        }
        let (f, line) = site_str(l.site.load(Ordering::Relaxed));
        crate::serial_println!(
            "[lockdep] watchdog: '{}' held {} ms by cpu{} (taken at {}:{})",
            l.name, held, l.owner.load(Ordering::Relaxed) as i32, f, line
        );
    }
}

/// One-line contention summary of the registered locks (heartbeat).
pub fn summary() {
    for slot in REGISTRY.iter() {
        let p = slot.load(Ordering::Acquire);
        if p.is_null() {
            continue;
        }
        let l = unsafe { &*p };
        crate::serial_println!(
            "[lockdep] '{}': {} acquisitions, {} contended",
            l.name,
            l.acquisitions.load(Ordering::Relaxed),
            l.contended.load(Ordering::Relaxed)
        );
    }
}
