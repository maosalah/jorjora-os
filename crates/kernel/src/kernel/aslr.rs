//! KASLR – Kernel Address Space Layout Randomization
//! ASLR  – User   Address Space Layout Randomization
//!
//! Provides entropy sources and address randomisation helpers.
//! On x86-64 the upper half (0xFFFF_8000_0000_0000+) is kernel space;
//! the lower half (0x0000_0000_0000_0000 .. 0x0000_7FFF_FFFF_FFFF) is user.

use core::sync::atomic::{AtomicU64, Ordering};

// ── Kernel virtual base (applied once at boot) ────────────────────────────
/// Randomised offset that a relocating loader *would* add to the kernel's load
/// address. MikroOS's bootloader maps the kernel at its fixed link address, so
/// this value is computed post-boot and recorded only — it is not applied.
static KASLR_OFFSET: AtomicU64 = AtomicU64::new(0);

// ── ASLR per-process state ─────────────────────────────────────────────────
/// Each new user process gets a fresh randomised mmap / stack base.
/// The values are stored in the PCB; this module provides the generator.

// ── Entropy source ────────────────────────────────────────────────────────
//
// All randomness comes from the kernel CSPRNG (`kernel::rng`, a reseeding
// ChaCha20 DRBG fed by RDSEED/RDRAND, TSC jitter and event timing). The old
// xoshiro256** PRNG — seeded once and never reseeded, and not cryptographic —
// is gone; `entropy64`/`random_bytes` keep their names for existing callers
// (salts, canaries, ELF stack slide, ISNs).

// ── Public entropy API ────────────────────────────────────────────────────

/// Return 64 cryptographically secure random bits (from `kernel::rng`).
pub fn entropy64() -> u64 {
    crate::kernel::rng::next_u64()
}

/// Seed the CSPRNG and record the (informational) KASLR offset. Call once at
/// early boot.
pub fn init() {
    crate::kernel::rng::init();
    if !crate::kernel::rng::self_test() {
        crate::serial_println!("[rng] WARNING: ChaCha20 self-test FAILED");
    }

    // The kernel is linked and mapped at a fixed address by the bootloader; no
    // relocation is applied at runtime. The offset below is only *recorded*
    // (for a future relocating loader) — it is NOT in force.
    let kaslr = entropy64() & KASLR_OFFSET_MASK;
    KASLR_OFFSET.store(kaslr, Ordering::SeqCst);

    crate::serial_println!(
        "[kaslr] candidate offset +{:#x} recorded (NOT applied: bootloader 0.9 maps the kernel, \
         its stack and the phys-memory window at fixed addresses; see docs/boot.md)",
        kaslr
    );
}

// ── KASLR ─────────────────────────────────────────────────────────────────

/// Alignment for KASLR offset (2 MiB)
const KASLR_ALIGN: u64 = 2 * 1024 * 1024;
/// Maximum randomisation range: 256 GiB (bits 38..0 of upper-half kernel)
const KASLR_OFFSET_MASK: u64 = 0x3F_FFFF_FFFF & !(KASLR_ALIGN - 1);

/// The randomised offset recorded at boot. NOT applied to the kernel mapping
/// (see `init`); informational only.
pub fn kaslr_offset() -> u64 {
    KASLR_OFFSET.load(Ordering::Relaxed)
}

/// Convert a kernel symbol address (as linked) to its runtime virtual address.
/// The kernel is not relocated at runtime (the recorded KASLR offset is not
/// applied), so the runtime address *is* the linked address.
#[inline]
pub fn kernel_virt(linked_addr: u64) -> u64 {
    linked_addr
}

// ── ASLR ─────────────────────────────────────────────────────────────────

/// User-space virtual memory layout constants
pub const USER_LOAD_BASE:  u64 = 0x0000_0040_0000_0000; // 256 GiB
pub const USER_MMAP_BASE:  u64 = 0x0000_7F00_0000_0000;
pub const USER_STACK_TOP:  u64 = 0x0000_7FFF_FFFF_0000;
#[allow(dead_code)]
const ASLR_ALIGN:          u64 = 4096;

/// Alignment for large mmap/stack randomisation (64 KiB)
const ASLR_LARGE_ALIGN: u64 = 64 * 1024;

/// Generate a randomised load base for a new user process ELF.
/// Stays within [USER_LOAD_BASE, USER_LOAD_BASE + 128 GiB).
pub fn aslr_load_base() -> u64 {
    let range: u64 = 0x20_0000_0000; // 128 GiB
    let rand = entropy64();
    let offset = (rand % (range / ASLR_LARGE_ALIGN)) * ASLR_LARGE_ALIGN;
    USER_LOAD_BASE + offset
}

/// Generate a randomised mmap region base.
/// Stays within [USER_MMAP_BASE, USER_MMAP_BASE + 32 GiB).
pub fn aslr_mmap_base() -> u64 {
    let range: u64 = 0x8_0000_0000; // 32 GiB
    let rand = entropy64();
    let offset = (rand % (range / ASLR_LARGE_ALIGN)) * ASLR_LARGE_ALIGN;
    USER_MMAP_BASE + offset
}

/// Generate a randomised stack top (grows downward from this address).
/// Randomises the top within a ±64 MiB window.
pub fn aslr_stack_top() -> u64 {
    let window: u64 = 64 * 1024 * 1024;
    let rand = entropy64();
    let offset = (rand % (window / ASLR_LARGE_ALIGN)) * ASLR_LARGE_ALIGN;
    USER_STACK_TOP - offset
}

/// Fill `buf` with cryptographically secure random bytes (from `kernel::rng`).
pub fn random_bytes(buf: &mut [u8]) {
    crate::kernel::rng::fill(buf);
}
