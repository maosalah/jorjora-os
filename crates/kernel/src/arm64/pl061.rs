//! PL061 GPIO controller, used for the power key: QEMU `virt` (without
//! ACPI) wires its `gpio-keys` KEY_POWER to a PL061 line and pulses it on
//! `system_powerdown` (QMP) / the host's power-off request. `platform`
//! finds the controller, the line and the controller's GIC SPI.
//!
//! The interrupt handler only latches the press. The orderly shutdown —
//! the same `kernel::power::shutdown_step` the GUI's power menu runs
//! through `SYS_POWER` (SIGTERM apps, stop services in reverse dependency
//! order, SIGKILL after the grace period), then `power::poweroff` (sync,
//! PSCI SYSTEM_OFF) — is driven from the timer tick ([`on_tick`]), at
//! points where the interrupted context holds no kernel locks.

use core::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};

const GPIODIR: usize = 0x400;
const GPIOIS: usize = 0x404;
const GPIOIBE: usize = 0x408;
const GPIOIEV: usize = 0x40c;
const GPIOIE: usize = 0x410;
const GPIOMIS: usize = 0x418;
const GPIOIC: usize = 0x41c;

static BASE: AtomicUsize = AtomicUsize::new(0);
static LINE: AtomicUsize = AtomicUsize::new(0);
static PRESSED: AtomicBool = AtomicBool::new(false);
static PRESSES: AtomicU64 = AtomicU64::new(0);

fn rd(off: usize) -> u32 {
    unsafe { crate::drivers::mmio::read((super::phys_to_virt(BASE.load(Ordering::Relaxed)) + off) as *const u32) }
}

fn wr(off: usize, v: u32) {
    unsafe { crate::drivers::mmio::write((super::phys_to_virt(BASE.load(Ordering::Relaxed)) + off) as *mut u32, v) }
}

/// Arm the power key, if the platform has one: input, rising edge,
/// interrupt through the GIC.
pub fn init() {
    let key = match super::platform::get().power_key {
        Some(k) => k,
        None => return,
    };
    BASE.store(key.gpio as usize, Ordering::Relaxed);
    LINE.store(key.line as usize, Ordering::Relaxed);
    let bit = 1u32 << key.line;
    wr(GPIOIE, rd(GPIOIE) & !bit);
    wr(GPIODIR, rd(GPIODIR) & !bit);
    wr(GPIOIS, rd(GPIOIS) & !bit); // edge
    wr(GPIOIBE, rd(GPIOIBE) & !bit); // one edge ...
    wr(GPIOIEV, rd(GPIOIEV) | bit); // ... rising
    wr(GPIOIC, bit);
    wr(GPIOIE, rd(GPIOIE) | bit);
    if super::gic::register(key.intid, false, "power key", on_irq) {
        crate::serial_println!(
            "[power] power key armed: PL061 {:#x} line {} (INTID {})",
            key.gpio, key.line, key.intid
        );
    }
}

fn on_irq() {
    let mis = rd(GPIOMIS);
    wr(GPIOIC, mis);
    if mis & (1 << LINE.load(Ordering::Relaxed)) != 0 {
        PRESSES.fetch_add(1, Ordering::Relaxed);
        if !PRESSED.swap(true, Ordering::AcqRel) {
            crate::serial_println!("[power] power key pressed: orderly shutdown");
        }
    }
}

/// Called every tick from a context that holds no kernel locks (user mode
/// or the idle loop). Once the key was pressed, advances the orderly
/// shutdown; when userspace is down, syncs and powers off (no return).
pub fn on_tick() {
    if !PRESSED.load(Ordering::Acquire) {
        return;
    }
    if crate::kernel::power::shutdown_step(0, false) {
        // The interrupted task may just have been killed: leave its address
        // space before syncing.
        crate::kernel::memory::switch_to_kernel_address_space();
        crate::kernel::power::poweroff();
    }
}

/// Power-key presses seen since boot.
pub fn presses() -> u64 {
    PRESSES.load(Ordering::Relaxed)
}
