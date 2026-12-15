//! Userspace synchronization primitives on top of the kernel futex, plus a
//! `spawn` helper that runs a closure on a new thread with its own mmap'd stack.
//!
//! All primitives keep their fast path entirely in user space (one atomic RMW);
//! the kernel is only entered to sleep (`futex_wait`) or to wake sleepers
//! (`futex_wake`). They are `no_std` and need no allocator.
//!
//! Thread identity: threads started with [`spawn`] get a tiny thread control
//! block (TCB) at their FS base (`thread_set_fs_base`; TPIDR_EL0 on aarch64)
//! holding their tid, so [`current_tid`] is a single thread-pointer-relative load. The first `spawn` installs a
//! TCB for the calling (main) thread too. A thread created with the raw
//! `thread_create` must call [`install_tcb`] before using `Mutex`.

use core::cell::UnsafeCell;
use core::marker::PhantomData;
use core::mem::{align_of, size_of, MaybeUninit};
use core::ops::{Deref, DerefMut};
use core::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};

use crate::{futex_wait, futex_wake, gettid, mmap_anon, munmap, thread_create, thread_exit, thread_join, thread_set_fs_base};

// ── Thread control block / current tid ──────────────────────────────────────────

/// Per-thread control block pointed to by the FS base.
#[repr(C)]
pub struct Tcb {
    /// Points at itself (x86-64 TLS convention: `fs:[0]` = TCB address).
    pub self_ptr: u64,
    /// This thread's tid.
    pub tid: u64,
}

/// Set once any thread has a TCB (so `fs:[8]` is readable on every thread that
/// follows the `spawn`/`install_tcb` discipline).
static TLS_READY: AtomicBool = AtomicBool::new(false);

/// TCB of the first thread to call `install_main_tcb` (normally `main`).
static mut MAIN_TCB: Tcb = Tcb { self_ptr: 0, tid: 0 };
static MAIN_TCB_DONE: AtomicBool = AtomicBool::new(false);

/// Install `tcb` as the calling thread's TCB (fills in tid + self pointer).
///
/// # Safety
/// `tcb` must stay valid for the rest of the thread's life.
pub unsafe fn install_tcb(tcb: *mut Tcb) {
    (*tcb).self_ptr = tcb as u64;
    (*tcb).tid = gettid();
    // aarch64: TPIDR_EL0 is EL0-writable, so set it directly as well as through
    // the syscall (which records it in the kernel's per-thread state for
    // context switches); x86 has no user-mode FS-base write without FSGSBASE.
    #[cfg(target_arch = "aarch64")]
    core::arch::asm!("msr tpidr_el0, {}", in(reg) tcb as u64, options(nostack, nomem, preserves_flags));
    thread_set_fs_base(tcb as u64);
    TLS_READY.store(true, Ordering::Release);
}

fn install_main_tcb() {
    if MAIN_TCB_DONE.swap(true, Ordering::AcqRel) {
        return;
    }
    unsafe { install_tcb(&raw mut MAIN_TCB) };
}

/// The calling thread's tid: an `fs:`-relative load once TCBs are in use, a
/// `gettid` syscall before that (single-threaded so far).
#[inline]
pub fn current_tid() -> u64 {
    if TLS_READY.load(Ordering::Acquire) {
        let tid: u64;
        #[cfg(target_arch = "x86_64")]
        unsafe { core::arch::asm!("mov {}, fs:[8]", out(reg) tid, options(nostack, readonly, preserves_flags)) };
        // aarch64: the TCB address lives in TPIDR_EL0 (the thread pointer).
        #[cfg(target_arch = "aarch64")]
        unsafe {
            core::arch::asm!(
                "mrs {t}, tpidr_el0",
                "ldr {t}, [{t}, #8]",
                t = out(reg) tid,
                options(nostack, readonly, preserves_flags),
            )
        };
        tid
    } else {
        gettid()
    }
}

// ── Mutex (priority-inheriting) ────────────────────────────────────────────────

const WAITERS: u32 = 1 << 31;
const OWNER_MASK: u32 = !WAITERS;

/// A futex-based mutex. The lock word holds the owner's tid (bit 31 = there may
/// be waiters), so a blocked waiter can name the owner to the kernel, which
/// boosts the owner to the waiter's priority until it unlocks (priority
/// inheritance). Uncontended lock/unlock never enter the kernel.
pub struct RawMutex {
    state: AtomicU32,
}

impl RawMutex {
    pub const fn new() -> Self {
        RawMutex { state: AtomicU32::new(0) }
    }

    pub fn try_lock(&self) -> bool {
        let me = (current_tid() as u32) & OWNER_MASK;
        self.state.compare_exchange(0, me, Ordering::Acquire, Ordering::Relaxed).is_ok()
    }

    pub fn lock(&self) {
        let me = (current_tid() as u32) & OWNER_MASK;
        if self.state.compare_exchange(0, me, Ordering::Acquire, Ordering::Relaxed).is_ok() {
            return;
        }
        loop {
            let cur = self.state.load(Ordering::Relaxed);
            if cur == 0 {
                // Free: take it, conservatively keeping WAITERS set (others may
                // still be asleep), so our unlock wakes one of them.
                if self
                    .state
                    .compare_exchange(0, me | WAITERS, Ordering::Acquire, Ordering::Relaxed)
                    .is_ok()
                {
                    return;
                }
                continue;
            }
            // Held: make sure the owner will wake us, then sleep naming it.
            let want = cur | WAITERS;
            if cur & WAITERS == 0
                && self
                    .state
                    .compare_exchange(cur, want, Ordering::Relaxed, Ordering::Relaxed)
                    .is_err()
            {
                continue;
            }
            futex_wait(&self.state, want, 0, (cur & OWNER_MASK) as u64);
        }
    }

    pub fn unlock(&self) {
        let prev = self.state.swap(0, Ordering::Release);
        if prev & WAITERS != 0 {
            futex_wake(&self.state, 1);
        }
    }

    /// Raw lock word (diagnostics/tests).
    pub fn word(&self) -> &AtomicU32 {
        &self.state
    }
}

/// A mutex protecting a `T`.
pub struct Mutex<T: ?Sized> {
    raw: RawMutex,
    data: UnsafeCell<T>,
}

unsafe impl<T: ?Sized + Send> Send for Mutex<T> {}
unsafe impl<T: ?Sized + Send> Sync for Mutex<T> {}

impl<T> Mutex<T> {
    pub const fn new(value: T) -> Self {
        Mutex { raw: RawMutex::new(), data: UnsafeCell::new(value) }
    }
}

impl<T: ?Sized> Mutex<T> {
    pub fn lock(&self) -> MutexGuard<'_, T> {
        self.raw.lock();
        MutexGuard { lock: self, _not_send: PhantomData }
    }

    pub fn try_lock(&self) -> Option<MutexGuard<'_, T>> {
        if self.raw.try_lock() {
            Some(MutexGuard { lock: self, _not_send: PhantomData })
        } else {
            None
        }
    }
}

pub struct MutexGuard<'a, T: ?Sized> {
    lock: &'a Mutex<T>,
    _not_send: PhantomData<*const ()>,
}

impl<T: ?Sized> Deref for MutexGuard<'_, T> {
    type Target = T;
    fn deref(&self) -> &T {
        unsafe { &*self.lock.data.get() }
    }
}

impl<T: ?Sized> DerefMut for MutexGuard<'_, T> {
    fn deref_mut(&mut self) -> &mut T {
        unsafe { &mut *self.lock.data.get() }
    }
}

impl<T: ?Sized> Drop for MutexGuard<'_, T> {
    fn drop(&mut self) {
        self.lock.raw.unlock();
    }
}

// ── Condvar ───────────────────────────────────────────────────────────────────

/// Condition variable (sequence-counter futex). Spurious wakeups are possible —
/// always wait in a loop on the predicate (or use [`Condvar::wait_while`]).
pub struct Condvar {
    seq: AtomicU32,
}

impl Condvar {
    pub const fn new() -> Self {
        Condvar { seq: AtomicU32::new(0) }
    }

    /// Atomically release `guard`'s mutex and sleep until notified; re-locks
    /// before returning.
    pub fn wait<'a, T: ?Sized>(&self, guard: MutexGuard<'a, T>) -> MutexGuard<'a, T> {
        let lock = guard.lock;
        let seq = self.seq.load(Ordering::Relaxed);
        drop(guard);
        futex_wait(&self.seq, seq, 0, 0);
        lock.lock()
    }

    /// Like `wait`, but gives up after `timeout_ms`. Returns (guard, timed_out).
    pub fn wait_timeout<'a, T: ?Sized>(&self, guard: MutexGuard<'a, T>, timeout_ms: u64) -> (MutexGuard<'a, T>, bool) {
        let lock = guard.lock;
        let seq = self.seq.load(Ordering::Relaxed);
        drop(guard);
        let r = futex_wait(&self.seq, seq, timeout_ms, 0);
        (lock.lock(), r == -110)
    }

    pub fn wait_while<'a, T, F: FnMut(&mut T) -> bool>(&self, mut guard: MutexGuard<'a, T>, mut cond: F) -> MutexGuard<'a, T> {
        while cond(&mut *guard) {
            guard = self.wait(guard);
        }
        guard
    }

    pub fn notify_one(&self) {
        self.seq.fetch_add(1, Ordering::Release);
        futex_wake(&self.seq, 1);
    }

    pub fn notify_all(&self) {
        self.seq.fetch_add(1, Ordering::Release);
        futex_wake(&self.seq, u32::MAX);
    }
}

// ── Semaphore ─────────────────────────────────────────────────────────────────

/// Counting semaphore.
pub struct Semaphore {
    count: AtomicU32,
    waiters: AtomicU32,
}

impl Semaphore {
    pub const fn new(initial: u32) -> Self {
        Semaphore { count: AtomicU32::new(initial), waiters: AtomicU32::new(0) }
    }

    pub fn try_acquire(&self) -> bool {
        let mut c = self.count.load(Ordering::Relaxed);
        while c > 0 {
            match self.count.compare_exchange_weak(c, c - 1, Ordering::Acquire, Ordering::Relaxed) {
                Ok(_) => return true,
                Err(v) => c = v,
            }
        }
        false
    }

    /// P / wait / down.
    pub fn acquire(&self) {
        loop {
            if self.try_acquire() {
                return;
            }
            self.waiters.fetch_add(1, Ordering::SeqCst);
            futex_wait(&self.count, 0, 0, 0);
            self.waiters.fetch_sub(1, Ordering::SeqCst);
        }
    }

    /// V / post / up.
    pub fn release(&self) {
        self.count.fetch_add(1, Ordering::SeqCst);
        if self.waiters.load(Ordering::SeqCst) != 0 {
            futex_wake(&self.count, 1);
        }
    }

    pub fn available(&self) -> u32 {
        self.count.load(Ordering::Relaxed)
    }
}

// ── RwLock ────────────────────────────────────────────────────────────────────

const WRITER: u32 = 1 << 31;

/// Reader-writer lock (readers count in the low bits, bit 31 = writer). Simple
/// and fair-ish: waiters sleep on the state word and every release wakes all.
pub struct RwLock<T: ?Sized> {
    state: AtomicU32,
    data: UnsafeCell<T>,
}

unsafe impl<T: ?Sized + Send> Send for RwLock<T> {}
unsafe impl<T: ?Sized + Send + Sync> Sync for RwLock<T> {}

impl<T> RwLock<T> {
    pub const fn new(value: T) -> Self {
        RwLock { state: AtomicU32::new(0), data: UnsafeCell::new(value) }
    }
}

impl<T: ?Sized> RwLock<T> {
    pub fn read(&self) -> RwLockReadGuard<'_, T> {
        loop {
            let s = self.state.load(Ordering::Relaxed);
            if s & WRITER == 0 {
                if self.state.compare_exchange_weak(s, s + 1, Ordering::Acquire, Ordering::Relaxed).is_ok() {
                    return RwLockReadGuard { lock: self };
                }
                continue;
            }
            futex_wait(&self.state, s, 0, 0);
        }
    }

    pub fn write(&self) -> RwLockWriteGuard<'_, T> {
        loop {
            let s = self.state.load(Ordering::Relaxed);
            if s == 0 {
                if self.state.compare_exchange_weak(0, WRITER, Ordering::Acquire, Ordering::Relaxed).is_ok() {
                    return RwLockWriteGuard { lock: self };
                }
                continue;
            }
            futex_wait(&self.state, s, 0, 0);
        }
    }
}

pub struct RwLockReadGuard<'a, T: ?Sized> {
    lock: &'a RwLock<T>,
}

impl<T: ?Sized> Deref for RwLockReadGuard<'_, T> {
    type Target = T;
    fn deref(&self) -> &T {
        unsafe { &*self.lock.data.get() }
    }
}

impl<T: ?Sized> Drop for RwLockReadGuard<'_, T> {
    fn drop(&mut self) {
        if self.lock.state.fetch_sub(1, Ordering::Release) == 1 {
            futex_wake(&self.lock.state, u32::MAX);
        }
    }
}

pub struct RwLockWriteGuard<'a, T: ?Sized> {
    lock: &'a RwLock<T>,
}

impl<T: ?Sized> Deref for RwLockWriteGuard<'_, T> {
    type Target = T;
    fn deref(&self) -> &T {
        unsafe { &*self.lock.data.get() }
    }
}

impl<T: ?Sized> DerefMut for RwLockWriteGuard<'_, T> {
    fn deref_mut(&mut self) -> &mut T {
        unsafe { &mut *self.lock.data.get() }
    }
}

impl<T: ?Sized> Drop for RwLockWriteGuard<'_, T> {
    fn drop(&mut self) {
        self.lock.state.store(0, Ordering::Release);
        futex_wake(&self.lock.state, u32::MAX);
    }
}

// ── Once ──────────────────────────────────────────────────────────────────────

const ONCE_NEW: u32 = 0;
const ONCE_RUNNING: u32 = 1;
const ONCE_DONE: u32 = 2;

/// Run a closure exactly once; concurrent callers wait for it to finish.
pub struct Once {
    state: AtomicU32,
}

impl Once {
    pub const fn new() -> Self {
        Once { state: AtomicU32::new(ONCE_NEW) }
    }

    pub fn is_completed(&self) -> bool {
        self.state.load(Ordering::Acquire) == ONCE_DONE
    }

    pub fn call_once<F: FnOnce()>(&self, f: F) {
        if self.is_completed() {
            return;
        }
        if self
            .state
            .compare_exchange(ONCE_NEW, ONCE_RUNNING, Ordering::Acquire, Ordering::Acquire)
            .is_ok()
        {
            f();
            self.state.store(ONCE_DONE, Ordering::Release);
            futex_wake(&self.state, u32::MAX);
            return;
        }
        while self.state.load(Ordering::Acquire) != ONCE_DONE {
            futex_wait(&self.state, ONCE_RUNNING, 0, 0);
        }
    }
}

// ── spawn ─────────────────────────────────────────────────────────────────────

/// Default stack size for [`spawn`] (the mapping is demand-zero, so only pages
/// actually touched cost memory).
pub const DEFAULT_STACK_SIZE: u64 = 64 * 1024;

/// Placed at the top of the new thread's stack mapping.
#[repr(C)]
struct Packet<F, R> {
    tcb: Tcb,
    f: MaybeUninit<F>,
    result: MaybeUninit<R>,
    has_result: AtomicU64,
}

extern "C" fn trampoline<F: FnOnce() -> R, R>(arg: u64) -> ! {
    let p = arg as *mut Packet<F, R>;
    unsafe {
        install_tcb(&raw mut (*p).tcb);
        let f = (*p).f.assume_init_read();
        let r = f();
        (*p).result.write(r);
        (*p).has_result.store(1, Ordering::Release);
    }
    thread_exit(0)
}

/// Handle to a thread started by [`spawn`]. `join` waits, returns the closure's
/// result and frees the stack. Dropping a handle without joining leaks the
/// stack mapping (and the zombie thread record) until the process exits.
pub struct JoinHandle<R> {
    tid: u64,
    base: u64,
    len: u64,
    packet: u64,
    _r: PhantomData<R>,
}

impl<R> JoinHandle<R> {
    pub fn tid(&self) -> u64 {
        self.tid
    }

    pub fn join(self) -> Result<R, i64> {
        thread_join(self.tid)?;
        // `result`'s offset in Packet<F, R> depends on F, which the handle no
        // longer knows; `spawn` recorded it just below the packet.
        let res = unsafe { core::ptr::read((self.packet + result_offset_slot(self.packet)) as *const R) };
        munmap(self.base, self.len);
        Ok(res)
    }
}

// The result's offset inside Packet<F, R> depends on F; `spawn` stores it in
// the u64 just below the packet so `join` (which only knows R) can find it.
fn result_offset_slot(packet: u64) -> u64 {
    unsafe { *((packet - 8) as *const u64) }
}

/// Run `f` on a new thread of this process with a [`DEFAULT_STACK_SIZE`] stack.
pub fn spawn<F, R>(f: F) -> Result<JoinHandle<R>, i64>
where
    F: FnOnce() -> R + Send + 'static,
    R: Send + 'static,
{
    spawn_with_stack(f, DEFAULT_STACK_SIZE)
}

/// Run `f` on a new thread whose stack is a fresh anonymous mapping of
/// `stack_size` bytes (an unmapped guard gap sits below it).
pub fn spawn_with_stack<F, R>(f: F, stack_size: u64) -> Result<JoinHandle<R>, i64>
where
    F: FnOnce() -> R + Send + 'static,
    R: Send + 'static,
{
    install_main_tcb();
    let len = (stack_size.max(16 * 1024) + 0xFFF) & !0xFFF;
    let base = mmap_anon(len);
    if base < 0 {
        return Err(base);
    }
    let base = base as u64;
    let top = base + len;
    let align = align_of::<Packet<F, R>>().max(16) as u64;
    let packet_addr = (top - size_of::<Packet<F, R>>() as u64) & !(align - 1);
    // One u64 below the packet records the result offset for `join`.
    let slot = packet_addr - 8;
    let stack_top = slot & !0xF;
    if stack_top <= base + 4096 {
        munmap(base, len);
        return Err(-22);
    }
    let p = packet_addr as *mut Packet<F, R>;
    unsafe {
        core::ptr::addr_of_mut!((*p).tcb).write(Tcb { self_ptr: 0, tid: 0 });
        core::ptr::addr_of_mut!((*p).has_result).write(AtomicU64::new(0));
        (*p).f = MaybeUninit::new(f);
        let off = core::ptr::addr_of!((*p).result) as u64 - packet_addr;
        *(slot as *mut u64) = off;
    }
    let tid = thread_create(trampoline::<F, R>, stack_top, packet_addr);
    if tid < 0 {
        // The closure was never started: drop it, free the stack.
        unsafe { (*p).f.assume_init_drop() };
        munmap(base, len);
        return Err(tid);
    }
    Ok(JoinHandle { tid: tid as u64, base, len, packet: packet_addr, _r: PhantomData })
}
