//! Hot-Plug Support
//!
//! Detects device arrival and removal events and notifies the driver
//! framework so the appropriate driver can be bound or unbound.
//!
//! Sources of hot-plug events:
//!  - ACPI GPIO/GPE notifications (stubbed for now)
//!  - PCI hot-plug via SHPC / PCIe native hot-plug (stubbed)
//!  - USB (stubbed)
//!  - Simulated software-inject (for testing via the `hotplug` shell command)

use alloc::string::String;
use alloc::vec::Vec;
use spin::Mutex;
use lazy_static::lazy_static;

use super::framework::{DeviceId, BusType, add_device, remove_device};

// ============================================================
// Event types
// ============================================================

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HotplugEvent {
    Arrived,
    Removed,
}

#[derive(Debug, Clone)]
pub struct HotplugNotification {
    pub event:   HotplugEvent,
    pub dev_id:  u32,   // ID in the driver framework (0 = not yet assigned)
    pub name:    String,
    pub bus:     BusType,
    pub vendor:  u32,
    pub device:  u32,
    pub io_base: u16,
    pub irq:     u8,
}

// ============================================================
// Listener callback type
// ============================================================

pub type HotplugListener = fn(&HotplugNotification);

// ============================================================
// Global state
// ============================================================

struct HotplugState {
    listeners: Vec<HotplugListener>,
    pending:   Vec<HotplugNotification>,
}

impl HotplugState {
    fn new() -> Self {
        HotplugState {
            listeners: Vec::new(),
            pending:   Vec::new(),
        }
    }
}

lazy_static! {
    static ref HOTPLUG: Mutex<HotplugState> = Mutex::new(HotplugState::new());
}

// ============================================================
// Public API
// ============================================================

/// Register a listener that will be called for each hot-plug event.
pub fn register_listener(f: HotplugListener) {
    HOTPLUG.lock().listeners.push(f);
}

/// Notify the system that a device has arrived.
pub fn device_arrived(name: &str, bus: BusType, vendor: u32, device: u32, io_base: u16, irq: u8) {
    crate::serial_println!("[hotplug] Arrived: {} ({:04x}:{:04x})", name, vendor, device);

    let dev_id_struct = DeviceId { bus, vendor, device, subvendor: 0, subdevice: 0, class: 0 };
    let fw_id = add_device(name, dev_id_struct, io_base, irq);

    let notif = HotplugNotification {
        event: HotplugEvent::Arrived,
        dev_id: fw_id,
        name: String::from(name),
        bus,
        vendor,
        device,
        io_base,
        irq,
    };

    dispatch(&notif);

    let mut hp = HOTPLUG.lock();
    hp.pending.push(notif);
}

/// Notify the system that a device has been removed.
pub fn device_removed(fw_dev_id: u32, name: &str) {
    crate::serial_println!("[hotplug] Removed: {} (id={})", name, fw_dev_id);

    remove_device(fw_dev_id);

    let notif = HotplugNotification {
        event: HotplugEvent::Removed,
        dev_id: fw_dev_id,
        name: String::from(name),
        bus: BusType::Unknown,
        vendor: 0, device: 0, io_base: 0, irq: 0,
    };

    dispatch(&notif);

    HOTPLUG.lock().pending.push(notif);
}

fn dispatch(n: &HotplugNotification) {
    // Take a snapshot of listeners to avoid holding the lock while calling them
    let listeners: Vec<HotplugListener> = HOTPLUG.lock().listeners.clone();
    for f in listeners {
        f(n);
    }
}

/// Drain and return all pending hot-plug events (consumed by poll-based UI).
pub fn drain_events() -> Vec<HotplugNotification> {
    let mut hp = HOTPLUG.lock();
    let mut out = Vec::new();
    core::mem::swap(&mut hp.pending, &mut out);
    out
}

/// Initialise the hot-plug subsystem.
pub fn init() {
    // In a real system we would:
    //  1. Register ACPI GPE handlers for PCI hot-plug
    //  2. Enumerate PCIe hot-plug controllers
    //  3. Register USB hub change notifications
    // For now we just mark the subsystem ready.
    crate::serial_println!("[hotplug] Subsystem initialised");
}
