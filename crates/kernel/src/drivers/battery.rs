//! Battery presence detection via the ACPI SBST (Smart Battery Subsystem)
//! static table.
//!
//! Scope, stated plainly: this checks for the presence of a STATIC ACPI table
//! (SBST) only — there is no AML/DSDT interpreter in this kernel. Most real
//! laptops report their battery through a Control Method Battery (`_BIF`/
//! `_BST`, device `_HID` "PNP0C0A") defined in AML bytecode inside the DSDT or
//! an SSDT, which this does NOT detect — doing that correctly requires
//! actually interpreting AML (a real ACPI method interpreter), a far larger
//! undertaking than a tray icon justifies, and one that can't be verified in
//! this environment anyway (see below).
//!
//! Why this is still the right amount of engineering: this kernel's only real
//! target is QEMU, and QEMU's default machine types (`pc`/`q35`, no
//! `-device`-level battery passthrough) synthesize NEITHER a Smart Battery
//! NOR a Control Method Battery — a real laptop with a real battery does not
//! exist as a test target here. So "no SBST table" and "the more thorough
//! AML-based check would also find nothing" agree on this platform: `present()
//! == false` is the correct, honest answer for the environment this actually
//! ships on, not a false negative masquerading as success. If this kernel is
//! ever booted on real hardware, this check will under-report (miss a real
//! Control Method Battery) — that limitation is deliberate and documented
//! here rather than papered over with a fabricated percentage.

use core::sync::atomic::{AtomicBool, Ordering};

static PRESENT: AtomicBool = AtomicBool::new(false);
static PROBED: AtomicBool = AtomicBool::new(false);

/// Probe once (idempotent) and cache the result.
pub fn init() {
    if PROBED.swap(true, Ordering::AcqRel) {
        return;
    }
    let found = probe_sbst();
    PRESENT.store(found, Ordering::Release);
    crate::serial_println!(
        "[battery] {}",
        if found {
            "ACPI SBST table found — battery subsystem present"
        } else {
            "no ACPI SBST table — no battery detected (expected under QEMU)"
        }
    );
}

/// Whether a battery subsystem was detected. See the module docs for exactly
/// what this does and doesn't check.
pub fn present() -> bool {
    PRESENT.load(Ordering::Relaxed)
}

/// Look for a checksum-valid "SBST" table in the ACPI tables parsed at boot
/// by `kernel::acpi` (RSDP → XSDT/RSDT, all checksums validated).
fn probe_sbst() -> bool {
    crate::kernel::acpi::has_table(b"SBST")
}
