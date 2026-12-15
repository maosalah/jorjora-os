//! aarch64 counterpart of `kernel::ioapic`: no IO-APIC. PCI interrupts go
//! through the GIC instead (`arm64::msi`, `arm64::kernel::interrupts::
//! route_device_irq`), so these report "absent".

pub const STORM_LIMIT: u32 = 2_000;
const MAX_ISA: usize = 16;

pub fn isa_vector(irq: u8) -> u8 {
    32 + irq
}
pub fn enabled() -> bool {
    false
}
pub fn route_isa(_irq: u8, _vector: u8) -> bool {
    false
}
pub fn route_pci(_irq_line: u8, _vector: u8) -> bool {
    false
}
pub fn unmask(_irq: u8) {}
pub fn mask(_irq: u8) {}
pub fn eoi(_vector: u8) {}
pub fn eoi_unhandled(_vector: u8) {}
pub fn tick() {}
pub fn line_counts() -> [u64; MAX_ISA] {
    [0; MAX_ISA]
}
pub fn init() {}
