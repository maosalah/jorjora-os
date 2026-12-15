//! aarch64 counterpart of `kernel::smp`: uniprocessor for now (QEMU `-smp 1`).
//! Secondary CPUs come up later through PSCI CPU_ON; until then everything
//! here is the single-CPU answer, and a TLB "shootdown" is a local flush.

use alloc::vec::Vec;
use core::sync::atomic::{AtomicU64, Ordering};

pub const MAX_CPUS: usize = 64;
pub const AP_TRAMPOLINE_ADDR: u32 = 0x8000;

#[derive(Debug, Clone)]
pub struct CpuInfo {
    pub cpu_id: u32,
    pub apic_id: u32,
    pub online: bool,
    pub ticks: u64,
    pub is_bsp: bool,
}

static USER_DISPATCHES: AtomicU64 = AtomicU64::new(0);
static SHOOTDOWNS: AtomicU64 = AtomicU64::new(0);

#[inline]
pub fn cpu_index() -> usize {
    0
}
pub fn online_mask() -> u64 {
    1
}
pub fn kick_cpu(_cpu: usize) -> bool {
    false
}
pub fn kick_received() {}
pub fn kicks_received(_cpu: usize) -> u64 {
    0
}
pub fn ap_timer_tick(_cpu_id: u32) {}
pub fn note_user_dispatch() {
    USER_DISPATCHES.fetch_add(1, Ordering::Relaxed);
}
pub fn user_dispatch_count(cpu: usize) -> u64 {
    if cpu == 0 { USER_DISPATCHES.load(Ordering::Relaxed) } else { 0 }
}
pub fn ap_ticks(_cpu_id: u32) -> u64 {
    0
}
pub fn shootdown_all_tlbs() {
    SHOOTDOWNS.fetch_add(1, Ordering::Relaxed);
    x86_64::instructions::tlb::flush_all();
}
pub fn on_tlb_shootdown_ipi() {}
pub fn note_active_as(_pml4: u64) {}
/// Address space `pml4` changed: the inner-shareable TLBI the mapper already
/// issued reaches every CPU, so there is nothing left to do here.
pub fn shootdown_as(_pml4: u64) {
    SHOOTDOWNS.fetch_add(1, Ordering::Relaxed);
}
pub fn shootdown_count() -> u64 {
    SHOOTDOWNS.load(Ordering::Relaxed)
}
pub fn init() {
    crate::serial_println!("[smp] aarch64: uniprocessor (secondary CPUs not started yet)");
}
pub fn cpu_count() -> u32 {
    1
}
pub fn is_smp() -> bool {
    false
}
pub fn current_cpu_id() -> u32 {
    0
}
pub fn cpu_list() -> Vec<CpuInfo> {
    alloc::vec![CpuInfo { cpu_id: 0, apic_id: 0, online: true, ticks: 0, is_bsp: true }]
}
pub fn drive_stress_test() {}
pub fn drive_stress_stage2() {}
