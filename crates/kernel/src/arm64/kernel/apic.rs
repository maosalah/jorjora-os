//! aarch64 counterpart of `kernel::apic`. Interrupts go through the GIC
//! (`arm64::gic`) and the tick through the generic timer (`arm64::timer`);
//! there is no local APIC, so these report "absent" and do nothing.

pub const ICR_INIT: u32 = 0x0500;
pub const ICR_STARTUP: u32 = 0x0600;
pub const ICR_ALL_EX_SELF: u32 = 2 << 18;
pub const ICR_LEVEL_ASSERT: u32 = 1 << 14;
pub const LAPIC_TIMER_VECTOR: u8 = 0x40;
pub const TLB_SHOOTDOWN_VECTOR: u8 = 0x41;
pub const KICK_VECTOR: u8 = 0x42;
pub const LAPIC_SPURIOUS_VECTOR: u8 = 0xFF;

pub fn read_reg(_offset: u32) -> u32 {
    0
}
pub fn write_reg(_offset: u32, _val: u32) {}
pub fn eoi() {}
pub fn start_periodic_timer() {}
pub fn timer_start_oneshot_raw(_count: u32, _masked: bool) {}
pub fn timer_current() -> u32 {
    0
}
pub fn timer_stop() {}
pub fn mask_lint0() {}
pub fn init() {}
/// MPIDR_EL1 affinity 0 (the CPU number on QEMU `virt`).
pub fn local_apic_id() -> u32 {
    let mpidr: u64;
    unsafe { core::arch::asm!("mrs {}, mpidr_el1", out(reg) mpidr, options(nomem, nostack)) };
    (mpidr & 0xff) as u32
}
pub fn is_enabled() -> bool {
    false
}
pub fn send_ipi(_dest_apic_id: u32, _delivery: u32, _vector: u8) {}
pub fn send_init_ipi_all() {}
pub fn send_startup_ipi(_apic_id: u32, _startup_page: u32) {}
