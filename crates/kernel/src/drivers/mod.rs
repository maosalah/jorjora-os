//! Driver Layer - MikroOS
//! 
//! Hardware drivers for the system

pub mod vga;
pub mod vga_font;
pub mod serial;
pub mod rtc;
pub mod keyboard;
#[cfg(target_arch = "x86_64")]
pub mod ata;
#[cfg(target_arch = "aarch64")]
#[path = "../arm64/drivers/ata.rs"]
pub mod ata;
pub mod network;
pub mod rtl8139;
pub mod ac97;
pub mod battery;
pub mod framebuffer;
pub mod virtio_gpu;
pub mod mouse;
pub mod framework;
pub mod hotplug;
pub mod pci;
pub mod usb;
pub mod xhci;
pub mod blockdev;
pub mod mmio;
pub mod gpt;
pub mod ahci;
pub mod nvme;
pub mod virtio_blk;

/// Initialize all drivers
pub fn init() {
    // Initialize serial port
    serial::init();
    
    // Initialize network
    network::init();
    
    // VGA is ready from start
    // Keyboard is managed via interrupts
}
