//! What the MikroOS UEFI loader handed over (`mikro_handoff::Handoff`), if
//! the kernel was booted by it. Legacy boots (bootloader 0.9 BIOS on x86,
//! QEMU `-kernel` on aarch64) have none and every accessor returns `None`.
//!
//! The arch entry code calls [`install`] once, before anything else runs;
//! the struct is copied here, so its storage may be reclaimed. Pointers inside
//! it (memory map, DTB, RSDP, ...) are PHYSICAL: convert them with
//! [`phys_to_virt`].

use mikro_handoff::{Handoff, MemRegion, HANDOFF_MAGIC, HANDOFF_VERSION};

static mut HANDOFF: Option<Handoff> = None;
static mut PHYS_OFFSET: u64 = 0;

/// Record the loader's handoff (if `h` is valid) and the virtual offset at
/// which physical memory is mapped. Called once by the entry code.
///
/// # Safety
/// `h` must point to a readable `Handoff` (or be null); single-threaded boot.
pub unsafe fn install(h: *const Handoff, phys_offset: u64) {
    unsafe {
        PHYS_OFFSET = phys_offset;
        if h.is_null() {
            return;
        }
        let h = core::ptr::read_unaligned(h);
        if h.magic == HANDOFF_MAGIC && h.version == HANDOFF_VERSION {
            HANDOFF = Some(h);
        }
    }
}

/// The loader's handoff, `None` on a legacy boot.
pub fn get() -> Option<&'static Handoff> {
    unsafe { (*core::ptr::addr_of!(HANDOFF)).as_ref() }
}

/// Was this boot done by the MikroOS UEFI loader?
pub fn is_uefi() -> bool {
    get().is_some()
}

pub fn phys_to_virt(pa: u64) -> u64 {
    pa + unsafe { PHYS_OFFSET }
}

/// The firmware memory map (empty on a legacy boot).
pub fn memory_map() -> &'static [MemRegion] {
    match get() {
        Some(h) if h.memmap != 0 => unsafe {
            core::slice::from_raw_parts(phys_to_virt(h.memmap) as *const MemRegion, h.memmap_len as usize)
        },
        _ => &[],
    }
}

/// Physical address of the flattened device tree: the loader's copy on a
/// UEFI boot, else what the arch entry recorded with [`set_legacy_dtb`]
/// (aarch64 `-kernel`: the bottom of RAM). 0 if none (x86).
pub fn dtb_phys() -> u64 {
    match get() {
        Some(h) if h.dtb != 0 => h.dtb,
        _ => unsafe { LEGACY_DTB },
    }
}

static mut LEGACY_DTB: u64 = 0;

/// Record where a legacy (non-UEFI) boot left the DTB. Boot CPU, early.
pub fn set_legacy_dtb(pa: u64) {
    unsafe { LEGACY_DTB = pa };
}

/// ACPI RSDP from the firmware's configuration table, if UEFI-booted.
pub fn rsdp() -> Option<u64> {
    get().map(|h| h.rsdp).filter(|&a| a != 0)
}

/// The user picked "Recovery mode" in the boot menu (or the loader forced
/// it): the kernel boots in safe mode (`kernel::bootcfg`).
pub fn recovery() -> bool {
    get().map_or(false, |h| h.recovery != 0)
}

/// One line on the serial log describing how the kernel was booted.
pub fn log_summary() {
    match get() {
        None => crate::serial_println!("[handoff] legacy boot (no UEFI handoff)"),
        Some(h) => {
            let hex: [u8; 8] = h.kernel_sha256[..8].try_into().unwrap_or([0; 8]);
            crate::serial_println!(
                "[handoff] UEFI boot: slot {} recovery={} secure_boot={} kernel_verified={} tpm_measured={} \
                 sha256={:02x}{:02x}{:02x}{:02x}{:02x}{:02x}{:02x}{:02x}.. memmap={} regions rsdp={:#x} dtb={:#x} \
                 smbios={:#x} fb={}x{}@{:#x} cmdline=\"{}\"",
                h.boot_slot as char, h.recovery, h.secure_boot, h.kernel_verified, h.tpm_measured,
                hex[0], hex[1], hex[2], hex[3], hex[4], hex[5], hex[6], hex[7],
                h.memmap_len, h.rsdp, h.dtb, h.smbios, h.fb.width, h.fb.height, h.fb.phys, h.cmdline_str()
            );
        }
    }
}
