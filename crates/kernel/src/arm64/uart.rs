//! PL011 UART, with the same surface as `uart_16550::SerialPort` so
//! `drivers::serial` and the panic path (`klog::RawSerial`) drive it
//! unchanged on aarch64. Already configured by the firmware/QEMU; the base
//! is QEMU `virt`'s 0x0900_0000 until `platform` discovers the console
//! (`/chosen/stdout-path`) and [`set_base`] moves it.

use core::fmt;
use core::sync::atomic::{AtomicUsize, Ordering};

static BASE: AtomicUsize = AtomicUsize::new(0x0900_0000);
const DR: usize = 0x00;
const FR: usize = 0x18;
const FR_RXFE: u32 = 1 << 4;
const FR_TXFF: u32 = 1 << 5;

/// Switch the console to the PL011 at physical `phys` (must be mapped).
pub fn set_base(phys: u64) {
    if phys != 0 {
        BASE.store(phys as usize, Ordering::Relaxed);
    }
}

fn reg(off: usize) -> *mut u32 {
    (super::phys_to_virt(BASE.load(Ordering::Relaxed)) + off) as *mut u32
}

/// Transmit one byte (bounded wait for FIFO space, like the 16550 path).
pub fn put(b: u8) {
    unsafe {
        for _ in 0..100_000 {
            if crate::drivers::mmio::read(reg(FR)) & FR_TXFF == 0 {
                break;
            }
            core::hint::spin_loop();
        }
        crate::drivers::mmio::write(reg(DR), b as u32);
    }
}

/// A received byte, if one is waiting.
pub fn try_get() -> Option<u8> {
    unsafe {
        if crate::drivers::mmio::read(reg(FR)) & FR_RXFE != 0 {
            None
        } else {
            Some(crate::drivers::mmio::read(reg(DR)) as u8)
        }
    }
}

/// `uart_16550::SerialPort` look-alike; the port number is ignored (there is
/// one UART).
pub struct SerialPort;

impl SerialPort {
    pub const unsafe fn new(_base: u16) -> Self {
        SerialPort
    }

    pub fn init(&mut self) {}

    pub fn send(&mut self, b: u8) {
        put(b)
    }

    pub fn receive(&mut self) -> u8 {
        loop {
            if let Some(b) = try_get() {
                return b;
            }
            core::hint::spin_loop();
        }
    }
}

impl fmt::Write for SerialPort {
    fn write_str(&mut self, s: &str) -> fmt::Result {
        for b in s.bytes() {
            put(b);
        }
        Ok(())
    }
}
