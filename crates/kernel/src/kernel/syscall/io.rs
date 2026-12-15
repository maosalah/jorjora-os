//! User-space port-I/O syscalls (R6 — the user-space driver ABI).
//!
//! Lets a Ring-3 driver actually touch hardware (the "missing half" noted in §9:
//! a process could *claim* a device but not drive it). Gated by `HW_IO_PORT`.
//!
//! R6-P0 scopes the allowed ports to the **PCI configuration mechanism** and makes
//! it effectively read-only: `OUT` is permitted only to the config-address register
//! (0xCF8) and `IN` only from the config-data register (0xCFC), so a holder can
//! *enumerate* PCI (find/identify devices) but cannot reconfigure them or poke
//! arbitrary device registers. Per-device port-range grants tied to a driver claim
//! (and MMIO/IRQ delivery) are the next R6 steps.

use x86_64::instructions::port::Port;

use crate::kernel::scheduler::ProcessId;
use crate::kernel::security::Capability;

use super::abi::{SyscallError, SyscallResult};

const PCI_CONFIG_ADDR: u16 = 0xCF8; // 4-byte address register
const PCI_CONFIG_DATA: u16 = 0xCFC; // 4-byte data register

/// `io_out(port, size, value)` — write a hardware port. R6-P0 allows only the
/// PCI config *address* register (0xCF8..0xCFB).
pub(super) fn sys_io_out(pid: ProcessId, port: u64, size: u64, value: u64) -> SyscallResult {
    crate::kernel::security::check_permission(pid, Capability::HW_IO_PORT)?;
    let port = port as u16;
    // Allowed: the PCI config-address register, OR a per-device port range this
    // process was granted (R6-P7) — its claimed/served device's own I/O window.
    let pci_addr = (PCI_CONFIG_ADDR..PCI_CONFIG_ADDR + 4).contains(&port);
    if !pci_addr && !crate::drivers::framework::io_port_granted(pid, port) {
        return Err(SyscallError::EPERM);
    }
    unsafe {
        match size {
            1 => Port::<u8>::new(port).write(value as u8),
            2 => Port::<u16>::new(port).write(value as u16),
            4 => Port::<u32>::new(port).write(value as u32),
            _ => return Err(SyscallError::EINVAL),
        }
    }
    Ok(0)
}

/// `io_in(port, size)` → value. R6-P0 allows only the PCI config *data* register
/// (0xCFC..0xCFF), so a holder can read config space (enumerate) but not arbitrary
/// device ports.
pub(super) fn sys_io_in(pid: ProcessId, port: u64, size: u64) -> SyscallResult {
    crate::kernel::security::check_permission(pid, Capability::HW_IO_PORT)?;
    let port = port as u16;
    // Allowed: the PCI config-data register, OR a granted per-device port range (R6-P7).
    let pci_data = (PCI_CONFIG_DATA..PCI_CONFIG_DATA + 4).contains(&port);
    if !pci_data && !crate::drivers::framework::io_port_granted(pid, port) {
        return Err(SyscallError::EPERM);
    }
    let v = unsafe {
        match size {
            1 => Port::<u8>::new(port).read() as u64,
            2 => Port::<u16>::new(port).read() as u64,
            4 => Port::<u32>::new(port).read() as u64,
            _ => return Err(SyscallError::EINVAL),
        }
    };
    Ok(v as i64)
}

/// `io_grant(base, len)` — grant the caller the I/O-port range `[base, base+len)`,
/// where `base` must be the I/O base of a real registered device (R6-P7). Lets a
/// user driver reach its device's own registers beyond the PCI-config allowlist.
/// `HW_IO_PORT`-gated; the range is dropped when the process exits.
pub(super) fn sys_io_grant(pid: ProcessId, base: u64, len: u64) -> SyscallResult {
    crate::kernel::security::check_permission(pid, Capability::HW_IO_PORT)?;
    let base = base as u16;
    if !crate::drivers::framework::is_device_io_base(base) {
        return Err(SyscallError::ENXIO); // only real device I/O bases may be granted
    }
    if !crate::drivers::framework::owns_device_io_base(pid, base) {
        return Err(SyscallError::EPERM); // only the device's claimed user driver
    }
    let granted = crate::drivers::framework::grant_io_range(pid, base, len as u16);
    Ok(granted as i64)
}

/// `mmio_map(phys_base, len)` → user VA. Map a device's MMIO BAR (NX, uncached) into
/// the caller's address space (R6-P8). `phys_base` must be a real device's MMIO BAR
/// base (kernel-validated against PCI), so a holder cannot map arbitrary physical
/// memory. `HW_IO_PORT`-gated; mapped at a dedicated device-MMIO VA window. The frames
/// are device memory (not RAM), so process teardown skips them (as with the framebuffer).
pub(super) fn sys_mmio_map(pid: ProcessId, phys_base: u64, len: u64) -> SyscallResult {
    use x86_64::PhysAddr;
    crate::kernel::security::check_permission(pid, Capability::HW_IO_PORT)?;
    if !crate::drivers::framework::is_device_mmio_base(phys_base) {
        return Err(SyscallError::ENXIO); // only real device MMIO BARs may be mapped
    }
    if !crate::drivers::framework::owns_nic(pid) {
        return Err(SyscallError::EPERM); // only the NIC's claimed user driver
    }
    if len == 0 || len > 0x10000 {
        return Err(SyscallError::EINVAL); // cap a single device window at 64 KiB
    }
    let pml4_phys = {
        let pm = crate::kernel::process::PROCESS_MANAGER.lock();
        pm.get_process(pid).map(|p| p.page_table_phys).ok_or(SyscallError::ESRCH)?
    };
    if pml4_phys == 0 {
        return Err(SyscallError::EFAULT);
    }
    // Dedicated device-MMIO VA window, distinct from the framebuffer (0x6000…).
    const MMIO_USER_BASE: u64 = 0x0000_6400_0000_0000;
    let pages_bytes = (len + 0xFFF) & !0xFFF;
    crate::kernel::memory::map_physical_in_pml4(
        PhysAddr::new(pml4_phys),
        MMIO_USER_BASE,
        phys_base,
        pages_bytes,
    )
    .map_err(|_| SyscallError::ENOMEM)?;
    Ok(MMIO_USER_BASE as i64)
}

/// `irq_subscribe(irq)` — register the caller to receive events for IRQ line `irq`
/// (the IRQ→message wakeup primitive for user-space drivers). Returns the current
/// event count (the caller's baseline). Requires `HW_INTERRUPT`.
pub(super) fn sys_irq_subscribe(pid: ProcessId, irq: u64) -> SyscallResult {
    crate::kernel::security::check_permission(pid, Capability::HW_INTERRUPT)?;
    if irq as usize >= crate::kernel::irq_msg::MAX_IRQ {
        return Err(SyscallError::EINVAL);
    }
    Ok(crate::kernel::irq_msg::subscribe(pid, irq as usize) as i64)
}

/// `irq_wait(irq, last)` — block until IRQ line `irq`'s event count exceeds `last`,
/// then return the new count. Cooperative: returns `SYS_RETRY` (re-runs) while no new
/// event has arrived, so the caller sleeps until the IRQ fires. Requires `HW_INTERRUPT`.
pub(super) fn sys_irq_wait(pid: ProcessId, irq: u64, last: u64) -> SyscallResult {
    crate::kernel::security::check_permission(pid, Capability::HW_INTERRUPT)?;
    if irq as usize >= crate::kernel::irq_msg::MAX_IRQ {
        return Err(SyscallError::EINVAL);
    }
    // An RX-owning netd blocked here is still alive (this re-runs each tick under
    // SYS_RETRY); refresh its watchdog so an idle wait isn't mistaken for a crash.
    crate::drivers::network::netd_keepalive_on_wait(irq);
    let now = crate::kernel::irq_msg::count(irq as usize);
    if now > last {
        Ok(now as i64)
    } else {
        Ok(super::SYS_RETRY)
    }
}
