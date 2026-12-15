//! Device / ioctl boundary constants (userspace driver claim protocol).

pub const IOCTL_DRIVER_CLAIM: u64 = 0x4452_0001; // "DR": claim userspace driver
pub const IOCTL_DRIVER_RELEASE: u64 = 0x4452_0002; // "DR": release userspace driver
pub const IOCTL_DRIVER_INFO: u64 = 0x4452_0003; // "DR": list device ownership

pub const DEV_CLASS_UNKNOWN: u32 = 0;
pub const DEV_CLASS_STORAGE: u32 = 1;
pub const DEV_CLASS_INPUT: u32 = 2;
pub const DEV_CLASS_DISPLAY: u32 = 3;
pub const DEV_CLASS_SERIAL: u32 = 4;
pub const DEV_CLASS_NETWORK: u32 = 5;
pub const DEV_CLASS_SYSTEM: u32 = 6;
