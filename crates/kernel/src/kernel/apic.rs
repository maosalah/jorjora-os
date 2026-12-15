//! APIC / x2APIC Controller
//!
//! Supports both xAPIC (memory-mapped) and x2APIC (MSR-based) modes.
//! Replaces the legacy 8259 PIC for multi-processor systems.

// Hardware register/bit definitions are kept for completeness even when not
// all of them are referenced yet.
#![allow(dead_code)]

use core::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use x86_64::instructions::port::Port;

// ── APIC MSR addresses ────────────────────────────────────────────────────
const IA32_APIC_BASE_MSR: u32 = 0x1B;
const IA32_X2APIC_BASE: u32   = 0x800;

// ── xAPIC register offsets (relative to MMIO base) ───────────────────────
const APIC_ID_REG:      u32 = 0x020;
const APIC_VERSION_REG: u32 = 0x030;
const APIC_TPR:         u32 = 0x080;
const APIC_EOI:         u32 = 0x0B0;
const APIC_SVR:         u32 = 0x0F0;  // Spurious-Interrupt Vector Register
const APIC_ICR_LO:      u32 = 0x300;
const APIC_ICR_HI:      u32 = 0x310;
const APIC_LVT_TIMER:   u32 = 0x320;
const APIC_LVT_LINT0:   u32 = 0x350;
const APIC_TIMER_INIT:  u32 = 0x380;
const APIC_TIMER_CUR:   u32 = 0x390;
const APIC_TIMER_DIV:   u32 = 0x3E0;

// ── SVR / LVT flags ───────────────────────────────────────────────────────
const APIC_SVR_ENABLE:        u32 = 1 << 8;
const APIC_LVT_MASKED:        u32 = 1 << 16;
const APIC_LVT_TIMER_PERIODIC: u32 = 1 << 17;

// ── ICR delivery modes ────────────────────────────────────────────────────
pub const ICR_INIT:         u32 = 0x0500;
pub const ICR_STARTUP:      u32 = 0x0600;
pub const ICR_ALL_EX_SELF:  u32 = 2 << 18; // shorthand: all excluding self
pub const ICR_LEVEL_ASSERT: u32 = 1 << 14;

/// Default xAPIC MMIO base (read from MSR on real hw)
const DEFAULT_APIC_BASE: u64 = 0xFEE0_0000;

/// Timer vector assigned to Local APIC timer
pub const LAPIC_TIMER_VECTOR: u8 = 0x40; // 64 – above PIC range (0-47)
/// TLB shootdown IPI vector (inter-processor)
pub const TLB_SHOOTDOWN_VECTOR: u8 = 0x41;
/// "Kick" vector: the BSP's one-shot LAPIC timer (sub-tick deadlines, see
/// `timer`) AND the reschedule IPI any CPU sends to an idle CPU it just queued
/// work for. Its handler drains expired timers and dispatches if idle.
pub const KICK_VECTOR: u8 = 0x42;
/// Spurious vector
pub const LAPIC_SPURIOUS_VECTOR: u8 = 0xFF;

// ── Runtime state ─────────────────────────────────────────────────────────
static APIC_ENABLED: AtomicBool = AtomicBool::new(false);
static X2APIC_MODE:  AtomicBool = AtomicBool::new(false);
static APIC_BASE:    AtomicU32  = AtomicU32::new(0); // low 32 bits of MMIO base

// ============================================================
// MSR helpers (unsafe – must run in kernel mode)
// ============================================================

#[inline]
unsafe fn rdmsr(msr: u32) -> u64 {
    let lo: u32;
    let hi: u32;
    core::arch::asm!(
        "rdmsr",
        in("ecx") msr,
        out("eax") lo,
        out("edx") hi,
        options(nomem, nostack),
    );
    ((hi as u64) << 32) | (lo as u64)
}

#[inline]
unsafe fn wrmsr(msr: u32, val: u64) {
    let lo = val as u32;
    let hi = (val >> 32) as u32;
    core::arch::asm!(
        "wrmsr",
        in("ecx") msr,
        in("eax") lo,
        in("edx") hi,
        options(nomem, nostack),
    );
}

// ============================================================
// CPUID helper
// ============================================================

#[inline]
fn cpuid(leaf: u32) -> (u32, u32, u32, u32) {
    let (eax, ebx, ecx, edx): (u32, u32, u32, u32);
    unsafe {
        core::arch::asm!(
            "push rbx",
            "cpuid",
            "mov {ebx_out:e}, ebx",
            "pop rbx",
            inout("eax") leaf => eax,
            ebx_out = out(reg) ebx,
            out("ecx") ecx,
            out("edx") edx,
            options(nomem, nostack),
        );
    }
    (eax, ebx, ecx, edx)
}

fn has_apic() -> bool {
    let (_, _, _, edx) = cpuid(1);
    edx & (1 << 9) != 0
}

fn has_x2apic() -> bool {
    let (_, _, ecx, _) = cpuid(1);
    ecx & (1 << 21) != 0
}

// ============================================================
// xAPIC MMIO accessors
// ============================================================

#[inline]
unsafe fn apic_read(offset: u32) -> u32 {
    let phys_base = APIC_BASE.load(Ordering::Relaxed) as u64;
    let virt_base = crate::kernel::memory::get_phys_offset() + phys_base;
    let ptr = (virt_base + offset as u64) as *const u32;
    core::ptr::read_volatile(ptr)
}

#[inline]
unsafe fn apic_write(offset: u32, val: u32) {
    let phys_base = APIC_BASE.load(Ordering::Relaxed) as u64;
    let virt_base = crate::kernel::memory::get_phys_offset() + phys_base;
    let ptr = (virt_base + offset as u64) as *mut u32;
    core::ptr::write_volatile(ptr, val);
}

// ============================================================
// x2APIC MSR accessors
// ============================================================

#[inline]
unsafe fn x2apic_read(offset: u32) -> u32 {
    rdmsr(IA32_X2APIC_BASE + (offset >> 4)) as u32
}

#[inline]
unsafe fn x2apic_write(offset: u32, val: u32) {
    wrmsr(IA32_X2APIC_BASE + (offset >> 4), val as u64);
}

// ============================================================
// Public register read/write (dispatch to xAPIC or x2APIC)
// ============================================================

pub fn read_reg(offset: u32) -> u32 {
    unsafe {
        if X2APIC_MODE.load(Ordering::Relaxed) {
            x2apic_read(offset)
        } else {
            apic_read(offset)
        }
    }
}

pub fn write_reg(offset: u32, val: u32) {
    unsafe {
        if X2APIC_MODE.load(Ordering::Relaxed) {
            x2apic_write(offset, val);
        } else {
            apic_write(offset, val);
        }
    }
}

// ============================================================
// EOI
// ============================================================

/// Signal End-Of-Interrupt to the local APIC
#[inline]
pub fn eoi() {
    write_reg(APIC_EOI, 0);
}

// ============================================================
// Disable legacy 8259 PIC
// ============================================================

#[allow(dead_code)]
unsafe fn disable_pic() {
    // Mask all IRQs on both PIC chips
    let mut master_data: Port<u8> = Port::new(0xA1);
    let mut slave_data:  Port<u8> = Port::new(0x21);
    master_data.write(0xFF);
    slave_data.write(0xFF);
}

// ============================================================
// Local APIC timer
// ============================================================

/// Fallback initial count when calibration has not run (rough: ~100 Hz at a
/// ~1 GHz bus / 16). `timer::init` replaces it with a measured value.
const UNCALIBRATED_PERIODIC_COUNT: u32 = 100_000;

/// Start this CPU's local APIC timer in periodic mode firing
/// `LAPIC_TIMER_VECTOR` at `interrupts::TIMER_FREQ_HZ`, using the count
/// calibrated against the PIT (`timer::lapic_periodic_count`). Each CPU
/// programs its own LAPIC, so this is a true per-CPU preemption tick (APs).
pub fn start_periodic_timer() {
    let count = crate::kernel::timer::lapic_periodic_count().unwrap_or(UNCALIBRATED_PERIODIC_COUNT);
    write_reg(APIC_TIMER_DIV, 0x3); // divide by 16
    write_reg(APIC_LVT_TIMER, LAPIC_TIMER_VECTOR as u32 | APIC_LVT_TIMER_PERIODIC);
    write_reg(APIC_TIMER_INIT, count);
}

/// Program this CPU's LAPIC timer as a one-shot of `count` (divide-by-16)
/// counts on `KICK_VECTOR` (`masked` = count only, no interrupt — used by the
/// calibration). Only for CPUs whose LAPIC timer is not their periodic tick
/// (the BSP).
pub fn timer_start_oneshot_raw(count: u32, masked: bool) {
    write_reg(APIC_TIMER_DIV, 0x3);
    let mut lvt = KICK_VECTOR as u32; // one-shot mode (bits 17-18 = 0)
    if masked {
        lvt |= APIC_LVT_MASKED;
    }
    write_reg(APIC_LVT_TIMER, lvt);
    write_reg(APIC_TIMER_INIT, count);
}

/// Current-count register of this CPU's LAPIC timer.
pub fn timer_current() -> u32 {
    read_reg(APIC_TIMER_CUR)
}

/// Stop (and mask) this CPU's LAPIC timer.
pub fn timer_stop() {
    write_reg(APIC_TIMER_INIT, 0);
    write_reg(APIC_LVT_TIMER, APIC_LVT_MASKED | KICK_VECTOR as u32);
}

/// Mask LINT0 on this CPU. Firmware leaves the BSP's LINT0 in ExtINT ("virtual
/// wire") mode so the 8259 can deliver through the LAPIC; once the IO-APIC owns
/// device interrupts this keeps any stray/spurious 8259 interrupt out.
pub fn mask_lint0() {
    let v = read_reg(APIC_LVT_LINT0);
    write_reg(APIC_LVT_LINT0, v | APIC_LVT_MASKED);
}

// ============================================================
// Initialization
// ============================================================

/// Initialize the local APIC on the current CPU.
/// Call once per CPU (BSP during early boot, APs from SMP startup).
pub fn init() {
    if !has_apic() {
        crate::serial_println!("[apic] No APIC detected – staying on PIC");
        return;
    }

    unsafe {
        if has_x2apic() {
            // Enable x2APIC via IA32_APIC_BASE MSR bits [10] and [11]
            let base = rdmsr(IA32_APIC_BASE_MSR);
            wrmsr(IA32_APIC_BASE_MSR, base | (1 << 10) | (1 << 11));
            X2APIC_MODE.store(true, Ordering::SeqCst);
            crate::serial_println!("[apic] x2APIC mode enabled");
        } else {
            // xAPIC: record MMIO base (physical address – callers add phys offset)
            let base = rdmsr(IA32_APIC_BASE_MSR);
            let mmio_base = (base & 0xFFFF_F000) as u32;
            APIC_BASE.store(mmio_base, Ordering::SeqCst);
            crate::serial_println!("[apic] xAPIC mode, base={:#x}", mmio_base);
        }

        // Software-enable the APIC: set SVR bit 8, spurious vector = 0xFF.
        // The legacy PIC is NOT touched here: `ioapic::init` (BSP, after the
        // MADT is parsed) moves device IRQs to the IO-APIC and masks the PIC,
        // or leaves the PIC in charge when there is no IO-APIC. The BSP's
        // scheduler tick stays the PIT (via whichever controller); its LAPIC
        // timer is used one-shot for sub-tick deadlines (`timer`).
        let svr = read_reg(APIC_SVR);
        write_reg(APIC_SVR, svr | APIC_SVR_ENABLE | LAPIC_SPURIOUS_VECTOR as u32);

        // Set Task Priority Register to 0 (accept all interrupts)
        write_reg(APIC_TPR, 0);
    }

    APIC_ENABLED.store(true, Ordering::SeqCst);
    crate::serial_println!("[apic] Local APIC initialized (CPU {})", local_apic_id());
}

/// Return the APIC ID of the current CPU
pub fn local_apic_id() -> u32 {
    if !APIC_ENABLED.load(Ordering::Relaxed) {
        return 0;
    }
    let raw = read_reg(APIC_ID_REG);
    if X2APIC_MODE.load(Ordering::Relaxed) {
        raw
    } else {
        raw >> 24
    }
}

pub fn is_enabled() -> bool {
    APIC_ENABLED.load(Ordering::Relaxed)
}

// ============================================================
// Inter-Processor Interrupt (IPI) helpers (used by SMP)
// ============================================================

/// Send an IPI via the ICR
pub fn send_ipi(dest_apic_id: u32, delivery: u32, vector: u8) {
    let icr_lo = delivery | (vector as u32);
    if X2APIC_MODE.load(Ordering::Relaxed) {
        unsafe {
            // x2APIC: single 64-bit write to ICR MSR
            let val = ((dest_apic_id as u64) << 32) | (icr_lo as u64);
            wrmsr(IA32_X2APIC_BASE + (APIC_ICR_LO >> 4), val);
        }
    } else {
        // xAPIC: write HI first, then LO — with interrupts off so an IPI sent
        // from an interrupt handler on this CPU can't interleave the two writes.
        x86_64::instructions::interrupts::without_interrupts(|| {
            write_reg(APIC_ICR_HI, dest_apic_id << 24);
            write_reg(APIC_ICR_LO, icr_lo);
            // Wait for delivery
            unsafe {
                for _ in 0..1000 {
                    if apic_read(APIC_ICR_LO) & (1 << 12) == 0 {
                        break;
                    }
                    core::arch::asm!("pause", options(nomem, nostack));
                }
            }
        });
    }
}

/// Broadcast INIT IPI to all APs
pub fn send_init_ipi_all() {
    send_ipi(0xFF, ICR_INIT | ICR_LEVEL_ASSERT | ICR_ALL_EX_SELF, 0);
}

/// Send STARTUP IPI to a specific AP (vector encodes startup page >> 12)
pub fn send_startup_ipi(apic_id: u32, startup_page: u32) {
    let vector = (startup_page >> 12) as u8;
    send_ipi(apic_id, ICR_STARTUP, vector);
}
