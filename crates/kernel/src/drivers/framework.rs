//! Driver Framework
//!
//! Provides a unified interface for registering, probing, and managing
//! hardware drivers.  Drivers implement the `Driver` trait and register
//! themselves with the global `DRIVER_MANAGER`.  The bus layer (PCI, ISA,
//! etc.) calls `probe_all()` to match drivers to discovered devices.

use alloc::string::String;
use alloc::sync::Arc;
use alloc::vec::Vec;
use spin::Mutex;
use lazy_static::lazy_static;
use crate::kernel::scheduler::ProcessId;

// ============================================================
// Device / Bus types
// ============================================================

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BusType {
    Isa,
    Pci,
    Usb,
    VirtIO,
    Platform, // memory-mapped platform devices
    Unknown,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u32)]
pub enum DeviceClass {
    Unknown = 0,
    Storage = 1,
    Input = 2,
    Display = 3,
    Serial = 4,
    Network = 5,
    System = 6,
}

impl DeviceClass {
    pub fn as_str(self) -> &'static str {
        match self {
            DeviceClass::Unknown => "unknown",
            DeviceClass::Storage => "storage",
            DeviceClass::Input => "input",
            DeviceClass::Display => "display",
            DeviceClass::Serial => "serial",
            DeviceClass::Network => "network",
            DeviceClass::System => "system",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u32)]
pub enum DriverMode {
    None = 0,
    Kernel = 1,
    User = 2,
}

impl DriverMode {
    pub fn as_str(self) -> &'static str {
        match self {
            DriverMode::None => "none",
            DriverMode::Kernel => "kernel",
            DriverMode::User => "user",
        }
    }
}

#[derive(Debug, Clone)]
pub struct DeviceId {
    pub bus:      BusType,
    /// PCI: vendor_id; ISA: 0
    pub vendor:   u32,
    /// PCI: device_id; ISA: IRQ or I/O base
    pub device:   u32,
    /// PCI: subsystem vendor
    pub subvendor: u32,
    /// PCI: subsystem device
    pub subdevice: u32,
    /// PCI: class code
    pub class:    u32,
}

impl DeviceId {
    pub fn isa(irq: u32) -> Self {
        DeviceId { bus: BusType::Isa, vendor: 0, device: irq, subvendor: 0, subdevice: 0, class: 0 }
    }
    pub fn pci(vendor: u32, device: u32) -> Self {
        DeviceId { bus: BusType::Pci, vendor, device, subvendor: 0, subdevice: 0, class: 0 }
    }
    pub fn platform(device: u32) -> Self {
        DeviceId { bus: BusType::Platform, vendor: 0, device, subvendor: 0, subdevice: 0, class: 0 }
    }
}

// ============================================================
// Device descriptor
// ============================================================

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DeviceState {
    Absent,
    Detected,
    Bound,     // driver attached
    Active,
    Error,
    Removed,
}

#[derive(Debug, Clone)]
pub struct Device {
    pub id:       u32,        // sequential device number
    pub dev_id:   DeviceId,
    pub name:     String,
    pub class:    DeviceClass,
    pub state:    DeviceState,
    pub driver_name: Option<String>,
    pub driver_mode: DriverMode,
    pub owner_pid: Option<ProcessId>,
    /// Base I/O port (ISA / PCI BAR0 simplified)
    pub io_base:  u16,
    /// IRQ line
    pub irq:      u8,
}

// ============================================================
// Device quiescing (stop a device before releasing ownership)
// ============================================================

/// Minimal PCI config-space access (legacy CF8/CFC). Used only to quiesce a
/// device's DMA engine on teardown.
fn pci_read32(bus: u8, slot: u8, func: u8, offset: u8) -> u32 {
    use x86_64::instructions::port::Port;
    let addr = 0x8000_0000u32
        | ((bus as u32) << 16)
        | ((slot as u32) << 11)
        | ((func as u32) << 8)
        | ((offset as u32) & 0xFC);
    x86_64::instructions::interrupts::without_interrupts(|| unsafe {
        Port::<u32>::new(0xCF8).write(addr);
        Port::<u32>::new(0xCFC).read()
    })
}

fn pci_write32(bus: u8, slot: u8, func: u8, offset: u8, value: u32) {
    use x86_64::instructions::port::Port;
    let addr = 0x8000_0000u32
        | ((bus as u32) << 16)
        | ((slot as u32) << 11)
        | ((func as u32) << 8)
        | ((offset as u32) & 0xFC);
    x86_64::instructions::interrupts::without_interrupts(|| unsafe {
        Port::<u32>::new(0xCF8).write(addr);
        Port::<u32>::new(0xCFC).write(value);
    });
}

/// Mask a legacy (8259 PIC) IRQ line so a now-ownerless device cannot deliver an
/// interrupt into a handler whose state has been torn down. Read-modify-write the
/// interrupt mask register with interrupts disabled to avoid a torn update.
fn mask_irq(irq: u8) {
    // IO-APIC redirection entry or 8259 mask bit, whichever controller is active.
    crate::kernel::interrupts::mask_irq(irq);
}

/// For a PCI device, clear Bus Master Enable (and memory/IO decode) in the command
/// register so its DMA engine stops touching memory. Scans bus 0 for the matching
/// vendor/device (the framework doesn't record the PCI location). Best-effort.
fn pci_disable_bus_master(vendor: u16, device: u16) {
    for slot in 0u8..32 {
        let id = pci_read32(0, slot, 0, 0x00);
        if (id & 0xFFFF) as u16 == vendor && (id >> 16) as u16 == device {
            // Command register at offset 0x04: bit1=MEM space, bit2=Bus Master.
            let cmd = pci_read32(0, slot, 0, 0x04);
            let new = cmd & !0b110;
            pci_write32(0, slot, 0, 0x04, new);
            return;
        }
    }
}

/// Bring a device to a safe, inert state before its (user-driver) ownership is
/// revoked: stop DMA and mask its interrupt. Without this, a process exiting with a
/// DMA-capable device still programmed could let the device write into recycled
/// kernel/process memory after the address space is reclaimed.
fn quiesce_device(dev: &Device) {
    if dev.dev_id.bus == BusType::Pci {
        pci_disable_bus_master(dev.dev_id.vendor as u16, dev.dev_id.device as u16);
    }
    if dev.irq != 0 {
        mask_irq(dev.irq);
    }
    crate::serial_println!(
        "[driver] quiesced '{}' (bus={:?} irq={})",
        dev.name, dev.dev_id.bus, dev.irq
    );
}

// ============================================================
// Driver trait (object-safe)
// ============================================================

pub trait Driver: Send + Sync {
    fn name(&self) -> &'static str;
    fn matches(&self, dev: &Device) -> bool;
    fn probe(&self, dev: &mut Device) -> Result<(), &'static str>;
    fn remove(&self, dev: &mut Device);
}

// ============================================================
// Driver manager
// ============================================================

pub struct DriverManager {
    devices: Vec<Device>,
    next_dev_id: u32,
    /// Registered drivers (name → trait object). `Arc` so a driver can be cloned out
    /// of the manager and its probe()/remove() callbacks invoked WITHOUT holding the
    /// manager lock (see the free functions below).
    drivers: Vec<(&'static str, Arc<dyn Driver>)>,
}

impl DriverManager {
    fn new() -> Self {
        DriverManager {
            devices: Vec::new(),
            next_dev_id: 1,
            drivers: Vec::new(),
        }
    }

    /// Register a driver
    pub fn register_driver(&mut self, driver: alloc::boxed::Box<dyn Driver>) {
        crate::serial_println!("[driver] Registered '{}'", driver.name());
        let name = driver.name();
        self.drivers.push((name, Arc::from(driver)));
    }

    /// Insert a detected device WITHOUT running any probe callback. Returns its id
    /// (or the existing id if a device of the same name is already present — names
    /// are treated as unique identifiers). Binding is done by the caller outside the
    /// lock. Returns 0 only if the device-id space is exhausted (never in practice).
    fn insert_detected(
        &mut self,
        name: &str,
        dev_id: DeviceId,
        class: DeviceClass,
        io_base: u16,
        irq: u8,
    ) -> u32 {
        // Identifier integrity: reject duplicate names so claims/lookups (which select
        // by name) are unambiguous.
        if let Some(existing) = self.devices.iter().find(|d| d.name == name) {
            crate::serial_println!(
                "[driver] device '{}' already present (id={}), not re-adding",
                name, existing.id
            );
            return existing.id;
        }
        let id = self.next_dev_id;
        // Guard against id-counter wrap (0 is reserved as "no id").
        match self.next_dev_id.checked_add(1) {
            Some(n) => self.next_dev_id = n,
            None => {
                crate::serial_println!("[driver] FATAL: device id space exhausted");
                return 0;
            }
        }
        let dev = Device {
            id,
            dev_id,
            name: String::from(name),
            class,
            state: DeviceState::Detected,
            driver_name: None,
            driver_mode: DriverMode::None,
            owner_pid: None,
            io_base,
            irq,
        };
        crate::serial_println!("[driver] Device detected: {} (id={})", name, id);
        self.devices.push(dev);
        id
    }

    /// Find a driver that matches device `id`, returning a cloned `Arc` to the driver
    /// and a clone of the device. The clones let the caller invoke `probe` OUTSIDE the
    /// manager lock; results are committed back via [`commit_bind`].
    fn matching_driver(&self, id: u32) -> Option<(Arc<dyn Driver>, Device)> {
        let dev = self.devices.iter().find(|d| d.id == id)?;
        if dev.state != DeviceState::Detected {
            return None;
        }
        for (_, driver) in &self.drivers {
            if driver.matches(dev) {
                return Some((driver.clone(), dev.clone()));
            }
        }
        None
    }

    /// Commit a successful out-of-lock probe back onto the live device (no-op if the
    /// device was removed meanwhile). Copies fields the probe may have mutated.
    fn commit_bind(&mut self, id: u32, driver_name: &'static str, probed: &Device) {
        if let Some(dev) = self.devices.iter_mut().find(|d| d.id == id) {
            dev.io_base = probed.io_base;
            dev.irq = probed.irq;
            dev.class = probed.class;
            dev.state = DeviceState::Active;
            dev.driver_name = Some(String::from(driver_name));
            dev.driver_mode = DriverMode::Kernel;
            dev.owner_pid = None;
        }
    }

    /// Take a device out of the table (hot-unplug), returning it plus a cloned `Arc`
    /// to its bound driver (if any) so `remove()` can run outside the manager lock.
    fn take_device(&mut self, id: u32) -> Option<(Device, Option<Arc<dyn Driver>>)> {
        let pos = self.devices.iter().position(|d| d.id == id)?;
        let mut dev = self.devices.remove(pos);
        dev.state = DeviceState::Removed;
        let driver = dev.driver_name.as_ref().and_then(|n| {
            self.drivers
                .iter()
                .find(|(name, _)| *name == n.as_str())
                .map(|(_, d)| d.clone())
        });
        Some((dev, driver))
    }

    /// Ids of all currently-unbound (Detected) devices — used to drive an out-of-lock
    /// re-probe sweep.
    fn unbound_ids(&self) -> Vec<u32> {
        self.devices
            .iter()
            .filter(|d| d.state == DeviceState::Detected)
            .map(|d| d.id)
            .collect()
    }

    pub fn claim_user_driver(
        &mut self,
        pid: ProcessId,
        device_name: &str,
        driver_name: &str,
        class: DeviceClass,
    ) -> Result<u32, &'static str> {
        let dev = self.devices.iter_mut()
            .find(|d| d.name == device_name)
            .ok_or("device not found")?;

        if dev.class != DeviceClass::Unknown && class != DeviceClass::Unknown && dev.class != class {
            return Err("driver class does not match device");
        }
        if dev.driver_mode == DriverMode::Kernel {
            return Err("device is owned by a kernel driver");
        }
        if dev.driver_mode == DriverMode::User && dev.owner_pid != Some(pid) {
            return Err("device already owned by another user driver");
        }

        // CAPABILITY ESTABLISHMENT: owning a device grants real hardware reach, so the
        // claiming process must actually hold the matching capabilities — checked here
        // at the ownership layer, not only at the syscall entry. Every device needs
        // port access; an IRQ-bearing device needs interrupt authority; a DMA-capable
        // class (network/storage bus masters) needs DMA authority.
        use crate::kernel::security::{has_capability, Capability};
        if !has_capability(pid, Capability::HW_IO_PORT) {
            return Err("missing HW_IO_PORT capability");
        }
        if dev.irq != 0 && !has_capability(pid, Capability::HW_INTERRUPT) {
            return Err("missing HW_INTERRUPT capability");
        }
        let dma_class = matches!(dev.class, DeviceClass::Network | DeviceClass::Storage);
        if dma_class && !has_capability(pid, Capability::HW_DMA) {
            return Err("missing HW_DMA capability");
        }

        dev.state = DeviceState::Active;
        dev.driver_name = Some(String::from(driver_name));
        dev.driver_mode = DriverMode::User;
        dev.owner_pid = Some(pid);
        if dev.class == DeviceClass::Unknown {
            dev.class = class;
        }
        crate::serial_println!(
            "[driver] user driver '{}' pid={} claimed '{}'",
            driver_name,
            pid,
            dev.name
        );
        Ok(dev.id)
    }

    pub fn release_user_driver(&mut self, pid: ProcessId, device_name: &str) -> Result<(), &'static str> {
        let dev = self.devices.iter_mut()
            .find(|d| d.name == device_name)
            .ok_or("device not found")?;

        if dev.driver_mode != DriverMode::User || dev.owner_pid != Some(pid) {
            return Err("device is not owned by this process");
        }

        // Stop the device (DMA + IRQ) BEFORE dropping ownership.
        quiesce_device(dev);
        dev.state = DeviceState::Detected;
        dev.driver_name = None;
        dev.driver_mode = DriverMode::None;
        dev.owner_pid = None;
        crate::serial_println!("[driver] user driver pid={} released '{}'", pid, dev.name);
        Ok(())
    }

    pub fn release_user_driver_pid(&mut self, pid: ProcessId) {
        for dev in self.devices.iter_mut() {
            if dev.driver_mode == DriverMode::User && dev.owner_pid == Some(pid) {
                crate::serial_println!("[driver] releasing '{}' from dead pid={}", dev.name, pid);
                // The owning process is already dead and its address space is about
                // to be (or has been) reclaimed — quiesce the device FIRST so a still
                // -running DMA engine can't write into recycled memory.
                quiesce_device(dev);
                dev.state = DeviceState::Detected;
                dev.driver_name = None;
                dev.driver_mode = DriverMode::None;
                dev.owner_pid = None;
            }
        }
    }

    pub fn list_devices(&self) -> Vec<DeviceInfo> {
        self.devices.iter().map(|d| DeviceInfo {
            id: d.id,
            name: d.name.clone(),
            bus_type: alloc::format!("{:?}", d.dev_id.bus),
            class: d.class,
            state: d.state,
            driver_name: d.driver_name.clone(),
            driver_mode: d.driver_mode,
            owner_pid: d.owner_pid,
            io_base: d.io_base as u32,
            irq: if d.irq == 0 { None } else { Some(d.irq) },
        }).collect()
    }
}

lazy_static! {
    pub static ref DRIVER_MANAGER: Mutex<DriverManager> = Mutex::new(DriverManager::new());
}

// ============================================================
// Per-device I/O-port grants (R6-P7)
// ============================================================
// The PCI-config allowlist (syscall/io.rs) lets a holder *enumerate* the bus but
// not touch a device's own registers. A user driver that legitimately owns/serves a
// device needs its actual I/O window. A grant records (pid, base, len): a contiguous
// port range a process may read/write. The base must match a real registered device's
// `io_base` (you can only be granted ranges that belong to actual hardware), and the
// length is capped to one device I/O window. Grants are revoked on process death.

/// Largest port window a single grant may cover (RTL8139 I/O space is 0x100; ATA is 8).
pub const MAX_IO_WINDOW: u16 = 256;

struct IoGrant {
    pid: ProcessId,
    base: u16,
    len: u16,
}

lazy_static! {
    static ref IO_GRANTS: Mutex<Vec<IoGrant>> = Mutex::new(Vec::new());
}

/// Known device MMIO BAR bases (R6-P8). A user driver may only be granted an MMIO
/// mapping for a base that the kernel itself discovered from PCI — never an arbitrary
/// physical address. Populated at framework init (currently the NIC's BAR1).
static NIC_MMIO_BASE: core::sync::atomic::AtomicU32 = core::sync::atomic::AtomicU32::new(0);

/// True iff `phys` is a real device's MMIO BAR base (so an MMIO grant targets actual
/// hardware, not arbitrary RAM/MMIO).
pub fn is_device_mmio_base(phys: u64) -> bool {
    let nic = NIC_MMIO_BASE.load(core::sync::atomic::Ordering::Relaxed) as u64;
    nic != 0 && phys == nic
}

/// True iff `base` is the I/O base of some registered device — so a grant can only
/// ever target real hardware, never an arbitrary port.
pub fn is_device_io_base(base: u16) -> bool {
    base != 0 && DRIVER_MANAGER.lock().devices.iter().any(|d| d.io_base == base)
}

/// True iff `pid` is the claimed user-mode driver of the device at I/O `base`.
/// Register access must follow device ownership: a bus-master's registers program
/// DMA addresses, so reaching a kernel-owned (or unclaimed) device's ports would
/// let the caller DMA into arbitrary physical memory, bypassing `HW_DMA` (which
/// `claim_user_driver` enforces for DMA-capable classes).
pub fn owns_device_io_base(pid: ProcessId, base: u16) -> bool {
    base != 0
        && DRIVER_MANAGER.lock().devices.iter().any(|d| {
            d.io_base == base && d.driver_mode == DriverMode::User && d.owner_pid == Some(pid)
        })
}

/// True iff `pid` is the claimed user-mode driver of a network device — the only
/// device whose MMIO BAR (`NIC_MMIO_BASE`) is mappable. Same rationale as
/// `owns_device_io_base`.
pub fn owns_nic(pid: ProcessId) -> bool {
    DRIVER_MANAGER.lock().devices.iter().any(|d| {
        d.class == DeviceClass::Network && d.driver_mode == DriverMode::User && d.owner_pid == Some(pid)
    })
}

/// Grant `pid` the port range `[base, base+len)` (len clamped to one device window).
/// Returns the granted length. Idempotent per (pid, base).
pub fn grant_io_range(pid: ProcessId, base: u16, len: u16) -> u16 {
    let len = len.min(MAX_IO_WINDOW).max(1);
    let mut g = IO_GRANTS.lock();
    if let Some(e) = g.iter_mut().find(|e| e.pid == pid && e.base == base) {
        e.len = e.len.max(len);
    } else {
        g.push(IoGrant { pid, base, len });
    }
    len
}

/// True iff `pid` holds a grant covering `port`.
pub fn io_port_granted(pid: ProcessId, port: u16) -> bool {
    IO_GRANTS.lock().iter().any(|e| {
        e.pid == pid && port >= e.base && (port as u32) < e.base as u32 + e.len as u32
    })
}

/// Drop all I/O-port grants for a (dead) process.
pub fn revoke_io_grants(pid: ProcessId) {
    IO_GRANTS.lock().retain(|e| e.pid != pid);
}

// ============================================================
// Convenience re-exports
// ============================================================

pub fn register_driver(driver: alloc::boxed::Box<dyn Driver>) {
    DRIVER_MANAGER.lock().register_driver(driver);
}

pub fn add_device(name: &str, dev_id: DeviceId, io_base: u16, irq: u8) -> u32 {
    add_device_with_class(name, dev_id, DeviceClass::Unknown, io_base, irq)
}

pub fn add_device_with_class(
    name: &str,
    dev_id: DeviceId,
    class: DeviceClass,
    io_base: u16,
    irq: u8,
) -> u32 {
    // Phase 1 (locked): insert the device and snapshot a matching driver + a copy of
    // the device. Phase 2 runs probe() with the lock RELEASED, so a driver callback
    // that re-enters the manager (registers a device, lists devices, claims another
    // device) can't deadlock on the non-reentrant manager lock.
    let (id, candidate) = {
        let mut mgr = DRIVER_MANAGER.lock();
        let id = mgr.insert_detected(name, dev_id, class, io_base, irq);
        let candidate = if id != 0 { mgr.matching_driver(id) } else { None };
        (id, candidate)
    };
    if let Some((driver, mut dev)) = candidate {
        match driver.probe(&mut dev) {
            Ok(()) => {
                DRIVER_MANAGER.lock().commit_bind(id, driver.name(), &dev);
                crate::serial_println!("[driver] '{}' bound to '{}'", driver.name(), dev.name);
            }
            Err(e) => crate::serial_println!("[driver] '{}' probe failed: {}", driver.name(), e),
        }
    }
    id
}

pub fn remove_device(id: u32) {
    // Take the device out under the lock, then run remove() with the lock released.
    let removed = DRIVER_MANAGER.lock().take_device(id);
    if let Some((mut dev, driver)) = removed {
        if let Some(driver) = driver {
            driver.remove(&mut dev);
        }
        crate::serial_println!("[driver] Device {} removed", id);
    }
}

/// Re-probe all unbound devices (e.g. after a new driver is registered). Each
/// probe() runs outside the manager lock.
pub fn probe_all() {
    let unbound = DRIVER_MANAGER.lock().unbound_ids();
    for id in unbound {
        let candidate = DRIVER_MANAGER.lock().matching_driver(id);
        if let Some((driver, mut dev)) = candidate {
            if driver.probe(&mut dev).is_ok() {
                DRIVER_MANAGER.lock().commit_bind(id, driver.name(), &dev);
            }
        }
    }
}

/// True if `pid` is the process currently scheduled on this CPU. Claims/releases
/// act on the live caller, so we derive the authenticated current process and refuse
/// to act on behalf of any other pid — the caller-supplied pid is never trusted
/// blindly. (Checked OUTSIDE the manager lock to keep lock ordering simple.)
fn is_authenticated_caller(pid: ProcessId) -> bool {
    crate::kernel::scheduler::SCHEDULER
        .lock()
        .current_pid()
        .map(|cur| cur == pid)
        .unwrap_or(false)
}

pub fn claim_user_driver(
    pid: ProcessId,
    device_name: &str,
    driver_name: &str,
    class: DeviceClass,
) -> Result<u32, &'static str> {
    if !is_authenticated_caller(pid) {
        return Err("not the authenticated caller");
    }
    DRIVER_MANAGER.lock().claim_user_driver(pid, device_name, driver_name, class)
}

pub fn release_user_driver(pid: ProcessId, device_name: &str) -> Result<(), &'static str> {
    if !is_authenticated_caller(pid) {
        return Err("not the authenticated caller");
    }
    DRIVER_MANAGER.lock().release_user_driver(pid, device_name)
}

pub fn release_user_driver_pid(pid: ProcessId) {
    DRIVER_MANAGER.lock().release_user_driver_pid(pid);
}

/// Public device summary (no references, safe to return from lock guard)
#[derive(Debug, Clone)]
pub struct DeviceInfo {
    pub id:       u32,
    pub name:     String,
    pub bus_type: String,
    pub class:    DeviceClass,
    pub state:    DeviceState,
    pub driver_name: Option<String>,
    pub driver_mode: DriverMode,
    pub owner_pid: Option<ProcessId>,
    pub io_base:  u32,
    pub irq:      Option<u8>,
}

/// Return a snapshot of registered devices.
pub fn list_devices() -> Vec<DeviceInfo> {
    DRIVER_MANAGER.lock().list_devices()
}


/// As `pci_find_rtl8139`, also returning the MMIO BAR1 base (offset 0x14, a memory
/// BAR: base in bits [31:4]) — used to grant a user driver an MMIO mapping (R6-P8).
fn pci_find_rtl8139_full() -> Option<(u16, u8, u32)> {
    const RTL_VENDOR: u16 = 0x10EC;
    const RTL_DEVICE: u16 = 0x8139;
    for slot in 0u8..32 {
        let id = pci_read32(0, slot, 0, 0x00);
        if (id & 0xFFFF) as u16 == RTL_VENDOR && (id >> 16) as u16 == RTL_DEVICE {
            // BAR0 (offset 0x10): bit0=1 ⇒ I/O space, base in bits [15:2].
            let bar0 = pci_read32(0, slot, 0, 0x10);
            let io_base = if bar0 & 0x1 != 0 { (bar0 & 0xFFFC) as u16 } else { 0 };
            // BAR1 (offset 0x14): bit0=0 ⇒ memory space, base in bits [31:4].
            let bar1 = pci_read32(0, slot, 0, 0x14);
            let mmio_base = if bar1 & 0x1 == 0 { bar1 & 0xFFFF_FFF0 } else { 0 };
            // Interrupt line is the low byte of config offset 0x3C.
            let irq = (pci_read32(0, slot, 0, 0x3C) & 0xFF) as u8;
            return Some((io_base, irq, mmio_base));
        }
    }
    None
}

/// Initialise the driver framework and register all built-in drivers.
pub fn init() {
    // Resolve the NIC's real resources from PCI BEFORE taking the manager lock
    // (pci helpers do their own port I/O; keep it off the lock).
    let (nic_io, nic_irq, nic_mmio) = pci_find_rtl8139_full().unwrap_or((0xC000, 11, 0));
    NIC_MMIO_BASE.store(nic_mmio, core::sync::atomic::Ordering::Relaxed);

    // Register built-in platform devices (IDE, keyboard, serial, network). No
    // drivers are registered yet, so these insert as Detected (no probe runs).
    let mut mgr = DRIVER_MANAGER.lock();

    // IDE primary channel
    mgr.insert_detected("ide0", DeviceId::isa(14), DeviceClass::Storage, 0x1F0, 14);
    // IDE secondary channel
    mgr.insert_detected("ide1", DeviceId::isa(15), DeviceClass::Storage, 0x170, 15);
    // PS/2 keyboard
    mgr.insert_detected("ps2kbd", DeviceId::isa(1), DeviceClass::Input, 0x60, 1);
    // COM1 serial
    mgr.insert_detected("serial0", DeviceId::isa(4), DeviceClass::Serial, 0x3F8, 4);
    // VGA text/display device. The low-level bootstrap remains kernel-owned,
    // but the console policy driver can be a Ring-3 daemon.
    mgr.insert_detected("vga0", DeviceId::platform(0xB8000), DeviceClass::Display, 0x3D4, 0);
    // RTL8139 NIC (QEMU default PCI NIC, vendor=0x10EC, device=0x8139), resources
    // read from PCI config (falls back to QEMU defaults if not found).
    mgr.insert_detected("eth0", DeviceId::pci(0x10EC, 0x8139), DeviceClass::Network, nic_io, nic_irq);

    crate::serial_println!("[driver] Framework initialised ({} devices)", mgr.devices.len());
}
