//! Device syscall: `ioctl` for userspace driver management.
//!
//! The single `ioctl` entry multiplexes the `DR`-prefixed driver requests a
//! Ring-3 driver process uses to claim a device (taking ownership + I/O-port
//! access), release it, or enumerate the device table. Claiming is gated by the
//! `HW_IO_PORT` capability. The conversion helpers translate between the kernel
//! `drivers::framework` types and the `#[repr(C)]` structs the userland sees.

use crate::kernel::scheduler::ProcessId;
use crate::kernel::security::Capability;

use super::abi::{SyscallError, SyscallResult, IOCTL_DRIVER_CLAIM, IOCTL_DRIVER_INFO, IOCTL_DRIVER_RELEASE};
use super::copy::{copy_object_from_user, copy_object_to_user};
use super::{fill_fixed, fixed_to_string};

/// Driver claim/release request, layout-compatible with userland `DriverClaim`.
#[repr(C)]
#[derive(Debug, Clone, Copy)]
struct SysDriverClaim {
    device: [u8; 32],
    driver: [u8; 32],
    class: u32,
    flags: u32,
}

/// Device-table entry, layout-compatible with userland `DriverInfo`.
#[repr(C)]
#[derive(Debug, Clone, Copy)]
pub(super) struct SysDriverInfo {
    id: u32,
    class: u32,
    state: u32,
    mode: u32,
    owner_pid: u64,
    io_base: u32,
    irq: u32,
    name: [u8; 32],
    driver: [u8; 32],
}

pub(super) fn device_state_code(state: crate::drivers::framework::DeviceState) -> u32 {
    match state {
        crate::drivers::framework::DeviceState::Absent => 0,
        crate::drivers::framework::DeviceState::Detected => 1,
        crate::drivers::framework::DeviceState::Bound => 2,
        crate::drivers::framework::DeviceState::Active => 3,
        crate::drivers::framework::DeviceState::Error => 4,
        crate::drivers::framework::DeviceState::Removed => 5,
    }
}

pub(super) fn driver_class_from_code(code: u32) -> Result<crate::drivers::framework::DeviceClass, SyscallError> {
    match code {
        0 => Ok(crate::drivers::framework::DeviceClass::Unknown),
        1 => Ok(crate::drivers::framework::DeviceClass::Storage),
        2 => Ok(crate::drivers::framework::DeviceClass::Input),
        3 => Ok(crate::drivers::framework::DeviceClass::Display),
        4 => Ok(crate::drivers::framework::DeviceClass::Serial),
        5 => Ok(crate::drivers::framework::DeviceClass::Network),
        6 => Ok(crate::drivers::framework::DeviceClass::System),
        _ => Err(SyscallError::EINVAL),
    }
}

pub(super) fn device_info_to_sys(info: crate::drivers::framework::DeviceInfo) -> SysDriverInfo {
    let mut out = SysDriverInfo {
        id: info.id,
        class: info.class as u32,
        state: device_state_code(info.state),
        mode: info.driver_mode as u32,
        owner_pid: info.owner_pid.unwrap_or(0),
        io_base: info.io_base,
        irq: info.irq.map(|irq| irq as u32).unwrap_or(0),
        name: [0; 32],
        driver: [0; 32],
    };
    fill_fixed(&mut out.name, info.name.as_bytes());
    if let Some(driver) = info.driver_name {
        fill_fixed(&mut out.driver, driver.as_bytes());
    }
    out
}

pub(super) fn sys_ioctl(pid: ProcessId, request: u64, arg1: u64, arg2: u64) -> SyscallResult {
    match request {
        IOCTL_DRIVER_CLAIM => {
            crate::kernel::security::check_permission(pid, Capability::HW_IO_PORT)?;
            let claim: SysDriverClaim = copy_object_from_user(pid, arg1)?;
            let device = fixed_to_string(&claim.device);
            let driver = fixed_to_string(&claim.driver);
            if device.is_empty() || driver.is_empty() {
                return Err(SyscallError::EINVAL);
            }
            let class = driver_class_from_code(claim.class)?;
            let dev_id = crate::drivers::framework::claim_user_driver(pid, &device, &driver, class)
                .map_err(|err| match err {
                    "device not found" => SyscallError::ENXIO,
                    "device already owned by another user driver" => SyscallError::EBUSY,
                    "device is owned by a kernel driver" => SyscallError::EBUSY,
                    "driver class does not match device" => SyscallError::EINVAL,
                    "not the authenticated caller" => SyscallError::EPERM,
                    "missing HW_IO_PORT capability"
                    | "missing HW_INTERRUPT capability"
                    | "missing HW_DMA capability" => SyscallError::EPERM,
                    _ => SyscallError::EIO,
                })?;
            Ok(dev_id as i64)
        }
        IOCTL_DRIVER_RELEASE => {
            crate::kernel::security::check_permission(pid, Capability::HW_IO_PORT)?;
            let claim: SysDriverClaim = copy_object_from_user(pid, arg1)?;
            let device = fixed_to_string(&claim.device);
            if device.is_empty() {
                return Err(SyscallError::EINVAL);
            }
            crate::drivers::framework::release_user_driver(pid, &device)
                .map_err(|err| match err {
                    "device not found" => SyscallError::ENXIO,
                    "device is not owned by this process" => SyscallError::EPERM,
                    "not the authenticated caller" => SyscallError::EPERM,
                    _ => SyscallError::EIO,
                })?;
            Ok(0)
        }
        IOCTL_DRIVER_INFO => {
            // Full hardware detail (io_base / irq / owner_pid / driver internals) is
            // reconnaissance-sensitive: only callers holding HW_ENUM see it. Everyone
            // else still gets a useful inventory (id/class/state/name) with the
            // attack-relevant fields redacted to zero.
            let full = crate::kernel::security::SECURITY
                .read()
                .check_capability(pid, Capability::HW_ENUM);
            let devices = crate::drivers::framework::list_devices();
            match devices.get(arg1 as usize).cloned() {
                Some(info) => {
                    let mut out = device_info_to_sys(info);
                    if !full {
                        out.io_base = 0;
                        out.irq = 0;
                        out.owner_pid = 0;
                        out.mode = 0;
                        out.driver = [0; 32];
                    }
                    copy_object_to_user(pid, arg2, &out)?;
                    Ok(1)
                }
                None => Ok(0),
            }
        }
        _ => Err(SyscallError::EINVAL),
    }
}
