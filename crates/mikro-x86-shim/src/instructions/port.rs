//! Access to I/O ports

use core::fmt;
use core::marker::PhantomData;
use core::sync::atomic::{AtomicU32, AtomicU64, Ordering};

pub use crate::structures::port::{PortRead, PortWrite};

// aarch64 has no I/O instructions. On QEMU `virt`, PCI I/O space is a 64 KiB
// MMIO window, so a "port" is an offset into it; the legacy 0xCF8/0xCFC
// configuration mechanism is emulated on top of ECAM so `drivers::pci` works
// unchanged. Ports with no PCI device behind them (ISA: PS/2, ATA, CMOS,
// COM1, PIC) read as all-ones and ignore writes, like an empty ISA bus, so
// those drivers simply probe "absent".

static PIO_VA: AtomicU64 = AtomicU64::new(0);
static ECAM_VA: AtomicU64 = AtomicU64::new(0);
static ECAM_BUSES: AtomicU32 = AtomicU32::new(0);
static CONFIG_ADDRESS: AtomicU32 = AtomicU32::new(0);

const CONFIG_ADDRESS_PORT: u16 = 0xCF8;
const CONFIG_DATA_PORT: u16 = 0xCFC;

/// Tell the shim where the PCI I/O window and the ECAM region are mapped
/// (kernel virtual addresses; 0 = absent) and how many buses ECAM covers.
pub fn set_platform(pio_va: u64, ecam_va: u64, ecam_buses: u32) {
    PIO_VA.store(pio_va, Ordering::SeqCst);
    ECAM_VA.store(ecam_va, Ordering::SeqCst);
    ECAM_BUSES.store(ecam_buses, Ordering::SeqCst);
}

/// The ECAM address the latched CONFIG_ADDRESS + `port` (0xCFC..0xCFF) names.
fn config_target(port: u16) -> Option<u64> {
    let a = CONFIG_ADDRESS.load(Ordering::SeqCst);
    let ecam = ECAM_VA.load(Ordering::SeqCst);
    if a & (1 << 31) == 0 || ecam == 0 {
        return None;
    }
    let bus = (a >> 16) & 0xff;
    if bus >= ECAM_BUSES.load(Ordering::SeqCst) {
        return None;
    }
    let devfn = (a >> 8) & 0xff;
    let reg = (a & 0xfc) as u64 + (port - CONFIG_DATA_PORT) as u64;
    Some(ecam + ((bus as u64) << 20) + ((devfn as u64) << 12) + reg)
}

#[inline]
fn pio_target(port: u16) -> Option<u64> {
    match PIO_VA.load(Ordering::Relaxed) {
        0 => None,
        base => Some(base + port as u64),
    }
}

// Single-register, no-writeback accesses: the only MMIO forms a hypervisor
// can emulate from the abort syndrome (see the kernel's `drivers::mmio`).
#[inline(always)]
unsafe fn mmio_read<T: Copy>(va: u64) -> T {
    let v: u32;
    unsafe {
        match core::mem::size_of::<T>() {
            1 => core::arch::asm!("ldrb {0:w}, [{1}]", out(reg) v, in(reg) va, options(nostack, readonly)),
            2 => core::arch::asm!("ldrh {0:w}, [{1}]", out(reg) v, in(reg) va, options(nostack, readonly)),
            _ => core::arch::asm!("ldr {0:w}, [{1}]", out(reg) v, in(reg) va, options(nostack, readonly)),
        }
        match core::mem::size_of::<T>() {
            1 => core::mem::transmute_copy(&(v as u8)),
            2 => core::mem::transmute_copy(&(v as u16)),
            _ => core::mem::transmute_copy(&v),
        }
    }
}

#[inline(always)]
unsafe fn mmio_write<T: Copy>(va: u64, value: T) {
    unsafe {
        match core::mem::size_of::<T>() {
            1 => core::arch::asm!("strb {0:w}, [{1}]", in(reg) core::mem::transmute_copy::<T, u8>(&value) as u32, in(reg) va, options(nostack)),
            2 => core::arch::asm!("strh {0:w}, [{1}]", in(reg) core::mem::transmute_copy::<T, u16>(&value) as u32, in(reg) va, options(nostack)),
            _ => core::arch::asm!("str {0:w}, [{1}]", in(reg) core::mem::transmute_copy::<T, u32>(&value), in(reg) va, options(nostack)),
        }
    }
}

macro_rules! port_rw {
    ($t:ty) => {
        impl PortRead for $t {
            #[inline]
            unsafe fn read_from_port(port: u16) -> $t {
                if port == CONFIG_ADDRESS_PORT && core::mem::size_of::<$t>() == 4 {
                    return CONFIG_ADDRESS.load(Ordering::SeqCst) as $t;
                }
                let target = if (CONFIG_DATA_PORT..CONFIG_DATA_PORT + 4).contains(&port) {
                    config_target(port)
                } else {
                    pio_target(port)
                };
                match target {
                    Some(va) => unsafe { mmio_read::<$t>(va) },
                    None => <$t>::MAX,
                }
            }
        }

        impl PortWrite for $t {
            #[inline]
            unsafe fn write_to_port(port: u16, value: $t) {
                if port == CONFIG_ADDRESS_PORT && core::mem::size_of::<$t>() == 4 {
                    CONFIG_ADDRESS.store(value as u32, Ordering::SeqCst);
                    return;
                }
                let target = if (CONFIG_DATA_PORT..CONFIG_DATA_PORT + 4).contains(&port) {
                    config_target(port)
                } else {
                    pio_target(port)
                };
                if let Some(va) = target {
                    unsafe { mmio_write::<$t>(va, value) };
                }
            }
        }
    };
}

port_rw!(u8);
port_rw!(u16);
port_rw!(u32);

mod sealed {
    pub trait Access {
        const DEBUG_NAME: &'static str;
    }
}

/// A marker trait for access types which allow reading port values.
pub trait PortReadAccess: sealed::Access {}

/// A marker trait for access types which allow writing port values.
pub trait PortWriteAccess: sealed::Access {}

/// An access marker type indicating that a port is only allowed to read values.
#[derive(Debug)]
pub struct ReadOnlyAccess(());

impl sealed::Access for ReadOnlyAccess {
    const DEBUG_NAME: &'static str = "ReadOnly";
}
impl PortReadAccess for ReadOnlyAccess {}

/// An access marker type indicating that a port is only allowed to write values.
#[derive(Debug)]
pub struct WriteOnlyAccess(());

impl sealed::Access for WriteOnlyAccess {
    const DEBUG_NAME: &'static str = "WriteOnly";
}
impl PortWriteAccess for WriteOnlyAccess {}

/// An access marker type indicating that a port is allowed to read or write values.
#[derive(Debug)]
pub struct ReadWriteAccess(());

impl sealed::Access for ReadWriteAccess {
    const DEBUG_NAME: &'static str = "ReadWrite";
}
impl PortReadAccess for ReadWriteAccess {}
impl PortWriteAccess for ReadWriteAccess {}

/// An I/O port.
///
/// The port reads or writes values of type `T` and has read/write access specified by `A`.
///
/// Use the provided marker types or aliases to get a port type with the access you need:
/// * `PortGeneric<T, ReadWriteAccess>` -> `Port<T>`
/// * `PortGeneric<T, ReadOnlyAccess>` -> `PortReadOnly<T>`
/// * `PortGeneric<T, WriteOnlyAccess>` -> `PortWriteOnly<T>`
pub struct PortGeneric<T, A> {
    port: u16,
    phantom: PhantomData<(T, A)>,
}

/// A read-write I/O port.
pub type Port<T> = PortGeneric<T, ReadWriteAccess>;

/// A read-only I/O port.
pub type PortReadOnly<T> = PortGeneric<T, ReadOnlyAccess>;

/// A write-only I/O port.
pub type PortWriteOnly<T> = PortGeneric<T, WriteOnlyAccess>;

impl<T, A> PortGeneric<T, A> {
    /// Creates an I/O port with the given port number.
    #[inline]
    pub const fn new(port: u16) -> PortGeneric<T, A> {
        PortGeneric {
            port,
            phantom: PhantomData,
        }
    }
}

impl<T: PortRead, A: PortReadAccess> PortGeneric<T, A> {
    /// Reads from the port.
    ///
    /// ## Safety
    ///
    /// This function is unsafe because the I/O port could have side effects that violate memory
    /// safety.
    #[inline]
    pub unsafe fn read(&mut self) -> T {
        unsafe { T::read_from_port(self.port) }
    }
}

impl<T: PortWrite, A: PortWriteAccess> PortGeneric<T, A> {
    /// Writes to the port.
    ///
    /// ## Safety
    ///
    /// This function is unsafe because the I/O port could have side effects that violate memory
    /// safety.
    #[inline]
    pub unsafe fn write(&mut self, value: T) {
        unsafe { T::write_to_port(self.port, value) }
    }
}

impl<T, A: sealed::Access> fmt::Debug for PortGeneric<T, A> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("PortGeneric")
            .field("port", &self.port)
            .field("size", &core::mem::size_of::<T>())
            .field("access", &format_args!("{}", A::DEBUG_NAME))
            .finish()
    }
}

impl<T, A> Clone for PortGeneric<T, A> {
    fn clone(&self) -> Self {
        Self {
            port: self.port,
            phantom: PhantomData,
        }
    }
}

impl<T, A> PartialEq for PortGeneric<T, A> {
    fn eq(&self, other: &Self) -> bool {
        self.port == other.port
    }
}

impl<T, A> Eq for PortGeneric<T, A> {}
