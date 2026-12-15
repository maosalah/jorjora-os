//! The boot handoff contract between the MikroOS UEFI loader
//! (`crates/mikro-uefi-boot`) and the kernel, plus the on-disk layout of the
//! EFI System Partition and its A/B boot state. Shared, `no_std`, no
//! dependencies: both sides build it for their own target.
//!
//! # Entry
//!
//! - **x86_64**: the loader recreates `bootloader` 0.9's environment
//!   (kernel segments at their virtual addresses, all RAM mapped at
//!   `BootInfo::physical_memory_offset`, a kernel stack, a
//!   `bootloader::BootInfo`) and jumps to `_start` with
//!   `rdi = &BootInfo`, `rsi = HANDOFF_MAGIC`, `rdx = &Handoff`. Both
//!   pointers are virtual addresses valid in that environment. The legacy BIOS
//!   path leaves `rsi` unrelated to the magic, so the kernel only trusts
//!   `rdx` when `rsi` matches.
//! - **aarch64**: the loader exits boot services, cleans the loaded image
//!   to the point of coherency, turns the MMU and caches off and branches to
//!   the kernel's physical entry at EL1 or EL2 with `x0 = &Handoff`
//!   (physical) and `x1 = HANDOFF_MAGIC`. Without the magic (QEMU
//!   `-kernel` boots) the kernel falls back to the DTB at the base of RAM.
//!
//! Everything a `Handoff` points to (memory map, DTB copy, command line)
//! lives in memory reported as [`MemKind::Loader`], which the kernel keeps
//! reserved until it no longer needs it.

#![no_std]

/// `"MIKROUEF"` little-endian.
pub const HANDOFF_MAGIC: u64 = 0x4645_554F_524B_494D;
pub const HANDOFF_VERSION: u32 = 1;

#[repr(u32)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MemKind {
    /// Free RAM.
    Usable = 1,
    /// Firmware/hardware reserved; never touch.
    Reserved = 2,
    /// ACPI tables; usable after the kernel is done parsing them.
    AcpiReclaim = 3,
    /// ACPI NVS; must be preserved (also across S3).
    AcpiNvs = 4,
    /// Memory-mapped I/O reported by the firmware.
    Mmio = 5,
    /// The kernel image (and, on x86, its boot stack and page tables).
    Kernel = 6,
    /// Loader data the `Handoff` points into (memory map, DTB copy, ...).
    Loader = 7,
    /// UEFI runtime services code/data; preserve if runtime services are used.
    RuntimeCode = 8,
    RuntimeData = 9,
    /// Faulty RAM.
    Unusable = 10,
}

#[repr(C)]
#[derive(Clone, Copy, Debug)]
pub struct MemRegion {
    pub start: u64,
    pub len: u64,
    pub kind: MemKind,
    pub _pad: u32,
}

#[repr(u32)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PixelFormat {
    None = 0,
    /// 32-bit 0x00RRGGBB (UEFI `PixelBlueGreenRedReserved8BitPerColor`).
    Xrgb8888 = 1,
    /// 32-bit 0x00BBGGRR.
    Xbgr8888 = 2,
}

/// The GOP framebuffer the firmware set up (informational: the kernel's own
/// display drivers still own the device).
#[repr(C)]
#[derive(Clone, Copy, Debug)]
pub struct Framebuffer {
    pub phys: u64,
    pub size: u64,
    pub width: u32,
    pub height: u32,
    /// Pixels per scanline.
    pub stride: u32,
    pub format: PixelFormat,
}

#[repr(C)]
#[derive(Clone, Copy, Debug)]
pub struct Handoff {
    pub magic: u64,
    pub version: u32,
    /// `size_of::<Handoff>()` as built by the loader.
    pub size: u32,

    /// Physical address and entry count of `[MemRegion]`, sorted by start,
    /// non-overlapping, covering every range the firmware reported.
    pub memmap: u64,
    pub memmap_len: u64,

    /// ACPI RSDP (2.0+ preferred), 0 if the firmware has none.
    pub rsdp: u64,
    /// Flattened device tree (aarch64; 0 on x86), copied to Loader memory.
    pub dtb: u64,
    /// SMBIOS 3.0 entry point, 0 if none.
    pub smbios: u64,
    /// The UEFI system table (runtime services are NOT virtualized; reserved
    /// for future use), 0 if unavailable.
    pub efi_system_table: u64,

    pub fb: Framebuffer,

    /// NUL-terminated kernel command line (same syntax as
    /// `MIKRO_BOOT_CMDLINE`/`/etc/boot.conf`, applied after the built-in
    /// defaults and before `/etc/boot.conf`).
    pub cmdline: [u8; 256],

    /// Slot the kernel was loaded from: b'A' or b'B'.
    pub boot_slot: u8,
    /// 1 when the user picked recovery mode (or rollback forced it): the
    /// kernel boots in safe mode.
    pub recovery: u8,
    /// 1 when UEFI Secure Boot was enabled (the `SecureBoot` variable).
    pub secure_boot: u8,
    /// 1 when the loader extended a TPM PCR with the kernel measurement.
    pub tpm_measured: u8,
    /// 1 when the kernel image's Ed25519 signature verified.
    pub kernel_verified: u8,
    pub _pad: [u8; 3],
    /// SHA-256 of the kernel image as loaded (what was measured).
    pub kernel_sha256: [u8; 32],
}

impl Handoff {
    pub fn memory_map(&self) -> &[MemRegion] {
        if self.memmap == 0 {
            return &[];
        }
        unsafe { core::slice::from_raw_parts(self.memmap as *const MemRegion, self.memmap_len as usize) }
    }

    pub fn cmdline_str(&self) -> &str {
        let n = self.cmdline.iter().position(|&b| b == 0).unwrap_or(self.cmdline.len());
        core::str::from_utf8(&self.cmdline[..n]).unwrap_or("")
    }
}

// ── EFI System Partition layout ────────────────────────────────────────────
//
//   /EFI/BOOT/BOOTX64.EFI or BOOTAA64.EFI   the loader (Secure Boot signs this)
//   /MIKRO/A/KERNEL.ELF   /MIKRO/A/KERNEL.SIG   slot A kernel + signature
//   /MIKRO/B/KERNEL.ELF   /MIKRO/B/KERNEL.SIG   slot B
//   /MIKRO/BOOTSTATE                              A/B state (below)
//
// KERNEL.SIG is the 64-byte Ed25519 signature over the raw KERNEL.ELF bytes
// (Ed25519 hashes internally). The public key is compiled into the loader.

pub const ESP_SLOT_DIRS: [&str; 2] = ["\\MIKRO\\A", "\\MIKRO\\B"];
pub const ESP_KERNEL: &str = "KERNEL.ELF";
pub const ESP_SIGNATURE: &str = "KERNEL.SIG";
pub const ESP_BOOTSTATE: &str = "\\MIKRO\\BOOTSTATE";

/// `/MIKRO/BOOTSTATE`: ASCII `key=value` lines, unknown keys ignored, at most
/// 512 bytes:
///
/// ```text
/// version=1
/// active=A            slot to boot (A or B)
/// tries=3             boots left for a slot in the `trial` state
/// state_A=good        good | trial | bad | empty
/// state_B=empty
/// recovery=0          1 = boot recovery once (the loader clears it)
/// ```
///
/// Loader: if `state_<active>` is `trial`, decrement `tries` and write the
/// file back BEFORE booting it; at 0 the slot becomes `bad` and the other
/// slot (if `good`) becomes active. A `bad` or `empty` active slot falls back
/// to the other one. Kernel: on reaching its boot milestone, if its slot is
/// `trial`, set it `good` and `tries=3`. The updater writes a new kernel to
/// the inactive slot, sets it `trial`, `tries=3`, and makes it `active`.
pub const BOOTSTATE_MAX: usize = 512;
pub const DEFAULT_TRIES: u8 = 3;
