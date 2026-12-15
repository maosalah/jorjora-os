//! R8 — vDSO fast path: a single **read-only page mapped into every process** that
//! the kernel updates each timer tick, so userspace can read the clock/tick counter
//! **without a ring transition** (no `int 0x80`/`syscall`). The page is RO + US + NX,
//! so a process can read it but never tamper with it.
//!
//! The kernel maps it at a fixed VA (`VDSO_BASE`) in each address space at process
//! creation; `SYS_VDSO_BASE` lets libmikro confirm it is mapped (and learn the VA)
//! once, after which reads are pure memory loads. Only global, read-mostly values
//! live here (tick, uptime, wall-clock) — `getpid` is per-process, so it stays a
//! one-time syscall cached in userspace.

use core::sync::atomic::{AtomicU64, Ordering};

/// Fixed user VA of the vDSO page (its own window, clear of fb/MMIO/SHM/mmap/stack).
pub const VDSO_BASE: u64 = 0x0000_6C00_0000_0000;
/// "mikroVD1" — identifies a valid, version-1 vDSO page.
pub const VDSO_MAGIC: u64 = 0x6D696B_726F5644;
pub const VDSO_VERSION: u32 = 1;

/// Layout of the shared page (must match libmikro's `VdsoData`).
#[repr(C)]
pub struct VdsoData {
    pub magic: u64,
    pub version: u32,
    pub timer_hz: u32,
    pub tick: u64,
    pub uptime_ms: u64,
    pub unix_secs: u64,
}

/// Kernel VA of the `VdsoData` (0 until `init`), and the page's physical address.
static VDSO_KVA: AtomicU64 = AtomicU64::new(0);
static VDSO_PHYS: AtomicU64 = AtomicU64::new(0);
static BOOT_UNIX: AtomicU64 = AtomicU64::new(0);

/// Allocate + initialise the vDSO page. `boot_unix_secs` is the wall-clock at boot
/// (from the RTC) used to derive `unix_secs` cheaply from uptime.
pub fn init(boot_unix_secs: u64) {
    let frames = match crate::kernel::memory::alloc_zeroed_frames(1) {
        Some(f) => f,
        None => return,
    };
    let phys = frames[0].start_address().as_u64();
    let phys_off = crate::kernel::memory::get_phys_offset();
    if phys_off == 0 {
        return;
    }
    let kva = phys_off + phys;
    // `on_tick` computes unix_secs = BOOT_UNIX + uptime_ms/1000, where uptime counts
    // from tick 0. The PIT has already run for part of boot, so anchor BOOT_UNIX to
    // the wall-clock that corresponds to *tick 0* (subtract the elapsed boot uptime),
    // otherwise the boot interval would be double-counted.
    let hz = crate::kernel::interrupts::TIMER_FREQ_HZ;
    let init_tick = crate::kernel::interrupts::TICKS.load(Ordering::Relaxed);
    let epoch_at_tick0 = boot_unix_secs.saturating_sub(init_tick / hz);
    let d = kva as *mut VdsoData;
    unsafe {
        (*d).magic = VDSO_MAGIC;
        (*d).version = VDSO_VERSION;
        (*d).timer_hz = hz as u32;
        (*d).tick = init_tick;
        (*d).uptime_ms = init_tick.saturating_mul(1000) / hz;
        (*d).unix_secs = boot_unix_secs;
    }
    BOOT_UNIX.store(epoch_at_tick0, Ordering::Relaxed);
    VDSO_PHYS.store(phys, Ordering::Relaxed);
    VDSO_KVA.store(kva, Ordering::SeqCst); // publish last (gates on_tick/map)
    crate::serial_println!("[vdso] shared time page at phys={:#x} -> user VA {:#x}", phys, VDSO_BASE);
}

/// Update the page from the timer ISR. Cheap, lock-free volatile writes; never
/// allocates or blocks (safe in interrupt context).
pub fn on_tick(tick: u64) {
    let kva = VDSO_KVA.load(Ordering::Relaxed);
    if kva == 0 {
        return;
    }
    let hz = crate::kernel::interrupts::TIMER_FREQ_HZ;
    let ms = tick.saturating_mul(1000) / hz;
    let d = kva as *mut VdsoData;
    unsafe {
        core::ptr::write_volatile(&mut (*d).tick, tick);
        core::ptr::write_volatile(&mut (*d).uptime_ms, ms);
        core::ptr::write_volatile(&mut (*d).unix_secs, BOOT_UNIX.load(Ordering::Relaxed) + ms / 1000);
    }
}

/// Re-anchor the published wall clock after the system time was set (settime /
/// NTP): the next tick publishes `unix_secs` relative to this value.
pub fn set_unix_now(unix_secs: u64) {
    let hz = crate::kernel::interrupts::TIMER_FREQ_HZ.max(1);
    let tick = crate::kernel::interrupts::TICKS.load(Ordering::Relaxed);
    let elapsed = tick.saturating_mul(1000) / hz / 1000;
    BOOT_UNIX.store(unix_secs.saturating_sub(elapsed), Ordering::Relaxed);
}

/// Physical address of the vDSO frame (0 if uninitialised).
pub fn phys() -> u64 {
    VDSO_PHYS.load(Ordering::Relaxed)
}

/// Map the vDSO page **read-only** into the address space `pml4_phys` at `VDSO_BASE`.
/// No-op (Ok) if the vDSO isn't initialised. Called for every process at creation.
pub fn map_into(pml4_phys: x86_64::PhysAddr) -> Result<(), crate::kernel::memory::MapError> {
    let phys = VDSO_PHYS.load(Ordering::Relaxed);
    if phys == 0 {
        return Ok(());
    }
    crate::kernel::memory::map_readonly_in_pml4(pml4_phys, VDSO_BASE, phys, 0x1000)
}
