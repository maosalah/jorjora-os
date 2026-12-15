//! PSCI (Power State Coordination Interface) — how QEMU `virt` (and real
//! arm64 hardware) powers off and resets. The conduit (`hvc` under a
//! hypervisor, `smc` with EL3 firmware) is the DTB's `/psci` `method`
//! (`platform`).

use super::platform::Conduit;

const SYSTEM_OFF: u64 = 0x8400_0008;
const SYSTEM_RESET: u64 = 0x8400_0009;

fn call(function: u64) {
    unsafe {
        match super::platform::get().psci {
            Conduit::Hvc => core::arch::asm!("hvc #0", inout("x0") function => _, options(nomem, nostack)),
            Conduit::Smc => core::arch::asm!("smc #0", inout("x0") function => _, options(nomem, nostack)),
            Conduit::None => crate::serial_println!("[power] no PSCI in the device tree"),
        }
    }
}

pub fn system_off() {
    crate::serial_println!("[power] PSCI SYSTEM_OFF via {:?}", super::platform::get().psci);
    call(SYSTEM_OFF);
}

pub fn system_reset() {
    crate::serial_println!("[power] PSCI SYSTEM_RESET via {:?}", super::platform::get().psci);
    call(SYSTEM_RESET);
}
