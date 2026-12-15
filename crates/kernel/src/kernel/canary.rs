//! Stack Canaries
//!
//! Provides per-thread stack canary values that are checked on function
//! return (via the compiler's `-Z stack-protector` or a manual prologue/
//! epilogue inserted by the kernel for kernel threads).
//!
//! The canary for each thread is stored in this module, keyed by TID.
//! The compiler inserts `__stack_chk_guard` reads/writes; we provide the
//! global and the fail handler.

use alloc::collections::BTreeMap;
use spin::Mutex;
use lazy_static::lazy_static;

use super::aslr;

// ── Global canary (used by compiler-generated checks) ─────────────────────
/// `__stack_chk_guard` – the compiler-generated stack protector reads this.
/// We randomise it at boot with hardware entropy.
#[no_mangle]
pub static mut __stack_chk_guard: u64 = 0;

// ── Per-thread canaries ────────────────────────────────────────────────────

lazy_static! {
    /// TID → canary value
    static ref THREAD_CANARIES: Mutex<BTreeMap<u64, u64>> = Mutex::new(BTreeMap::new());
}

// ── Initialisation ─────────────────────────────────────────────────────────
//
// The kernel is built with `-Z stack-protector=strong` (.cargo/config.toml):
// every function with an array / address-taken local copies
// `__stack_chk_guard` into its frame on entry and compares it on return. The
// guard therefore must be set exactly once, before any protected function
// that will later *return* is on the stack — otherwise that frame's saved
// copy (the old value) mismatches on return and `__stack_chk_fail` fires.
// `kernel_main` (which never returns) installs it as its very first action.

/// Draw the boot-time guard value from the kernel CSPRNG (`kernel::rng`, a
/// ChaCha20 DRBG seeded from RDSEED/RDRAND + TSC jitter; heap-free, so this
/// works before memory init). The low byte is forced to zero so string
/// overflows (which stop at NUL) can't reproduce the canary.
pub fn boot_guard_value() -> u64 {
    crate::kernel::rng::reseed_now();
    let v = crate::kernel::rng::next_u64() & !0xFF;
    if v == 0 { 0xDEAD_BEEF_CAFE_0000 } else { v }
}

/// Store the guard. A single inline `mov` — deliberately not
/// `ptr::write_volatile`, which in debug builds is an out-of-line,
/// stack-protected function whose own epilogue check would then see the guard
/// change under it. Must only be called from a frame that never returns
/// (`kernel_main`).
#[inline(always)]
pub fn install_guard(value: u64) {
    unsafe {
        core::arch::asm!(
            "mov qword ptr [{p}], {v}",
            p = in(reg) core::ptr::addr_of_mut!(__stack_chk_guard),
            v = in(reg) value,
            options(nostack, preserves_flags),
        );
    }
}

/// Report the stack-protector state. Must be called after `aslr::init()`.
/// Does NOT change the guard (see the note above).
pub fn init() {
    let g = unsafe { core::ptr::read_volatile(core::ptr::addr_of!(__stack_chk_guard)) };
    if g == 0 {
        crate::serial_println!("[canary] WARNING: __stack_chk_guard was never seeded");
    } else {
        crate::serial_println!(
            "[canary] stack protector active (-Z stack-protector=strong); guard seeded from CSPRNG at entry"
        );
    }
}

// ── Per-thread API ─────────────────────────────────────────────────────────

/// Generate and store a new canary for `tid`.  Called when a thread is created.
pub fn register_thread(tid: u64) {
    let canary = aslr::entropy64();
    THREAD_CANARIES.lock().insert(tid, canary);
}

/// Remove canary for `tid` when the thread exits.
pub fn unregister_thread(tid: u64) {
    THREAD_CANARIES.lock().remove(&tid);
}

/// Return the canary for `tid`, or the global canary if not found.
pub fn get_canary(tid: u64) -> u64 {
    THREAD_CANARIES.lock()
        .get(&tid)
        .copied()
        .unwrap_or_else(|| unsafe { __stack_chk_guard })
}

/// Verify a canary value against the stored value for `tid`.
/// Returns `true` if valid, `false` if the stack was smashed.
pub fn verify_canary(tid: u64, observed: u64) -> bool {
    observed == get_canary(tid)
}

// ── Compiler hook – __stack_chk_fail ─────────────────────────────────────

/// Called by the compiler when a stack canary mismatch is detected.
/// This is a kernel panic in production.
#[no_mangle]
pub extern "C" fn __stack_chk_fail() -> ! {
    // Identify the current thread (best-effort)
    let tid = current_tid();
    crate::serial_println!("[canary] *** STACK SMASHING DETECTED (TID {}) ***", tid);
    // In a real OS: send SIGSEGV to the process; here we panic the kernel.
    panic!("stack smashing detected");
}

fn current_tid() -> u64 {
    // Best-effort: ask the thread manager for the running thread
    // If not available return 0.
    #[cfg(feature = "threads")]
    {
        use crate::kernel::thread::THREAD_MANAGER;
        if let Some(mgr) = THREAD_MANAGER.try_lock() {
            return mgr.current_tid().unwrap_or(0);
        }
    }
    0
}

// ── Canary-protected kernel stack helper ─────────────────────────────────

/// A guard value placed at the top (high address, grows-down) of a stack.
pub struct StackGuard {
    pub addr: u64,
    pub expected: u64,
}

impl StackGuard {
    /// Plant a canary at the given virtual address.
    pub fn plant(addr: u64) -> Self {
        let val = aslr::entropy64();
        unsafe {
            core::ptr::write_volatile(addr as *mut u64, val);
        }
        StackGuard { addr, expected: val }
    }

    /// Check the canary; panics on mismatch.
    pub fn check(&self) {
        let actual = unsafe { core::ptr::read_volatile(self.addr as *const u64) };
        if actual != self.expected {
            panic!("kernel stack smashing at {:#x} (expected {:#x}, got {:#x})",
                self.addr, self.expected, actual);
        }
    }
}
