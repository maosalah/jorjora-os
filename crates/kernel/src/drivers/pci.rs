//! Generic PCI enumerator.
//!
//! Walks the whole PCI hierarchy through the legacy CF8/CFC configuration
//! mechanism: bus 0 (or every host bridge function when 00:00.0 is
//! multi-function), every device, every function of multi-function devices,
//! and recursively the secondary bus of every PCI-to-PCI bridge. For each
//! function it records the IDs, class/subclass/prog-if, interrupt line/pin and
//! decodes its BARs (I/O, 32-bit and 64-bit MMIO, prefetchable) including their
//! sizes (by the standard write-all-ones probe, done with decoding disabled
//! and interrupts off so nothing can touch a half-sized BAR).
//!
//! The scan runs once (`init`, or lazily on first lookup) and is cached; the
//! lookups hand out copies. Existing drivers keep their private bus-0 probes —
//! this module only makes a complete view available to new drivers (xHCI).

use alloc::vec::Vec;
use spin::Mutex;
use x86_64::instructions::port::Port;

// ── Raw configuration-space access ──────────────────────────────────────────

fn cfg_addr(bus: u8, dev: u8, func: u8, offset: u8) -> u32 {
    0x8000_0000u32
        | ((bus as u32) << 16)
        | (((dev & 0x1F) as u32) << 11)
        | (((func & 0x7) as u32) << 8)
        | ((offset as u32) & 0xFC)
}

/// Read a config dword (offset is rounded down to a dword boundary).
pub fn config_read32(bus: u8, dev: u8, func: u8, offset: u8) -> u32 {
    let addr = cfg_addr(bus, dev, func, offset);
    x86_64::instructions::interrupts::without_interrupts(|| unsafe {
        Port::<u32>::new(0xCF8).write(addr);
        Port::<u32>::new(0xCFC).read()
    })
}

/// Write a config dword (offset is rounded down to a dword boundary).
pub fn config_write32(bus: u8, dev: u8, func: u8, offset: u8, value: u32) {
    let addr = cfg_addr(bus, dev, func, offset);
    x86_64::instructions::interrupts::without_interrupts(|| unsafe {
        Port::<u32>::new(0xCF8).write(addr);
        Port::<u32>::new(0xCFC).write(value);
    })
}

pub fn config_read16(bus: u8, dev: u8, func: u8, offset: u8) -> u16 {
    (config_read32(bus, dev, func, offset) >> ((offset as u32 & 0x2) * 8)) as u16
}

pub fn config_read8(bus: u8, dev: u8, func: u8, offset: u8) -> u8 {
    (config_read32(bus, dev, func, offset) >> ((offset as u32 & 0x3) * 8)) as u8
}

// ── Command register bits ───────────────────────────────────────────────────
pub const CMD_IO_SPACE: u16 = 1 << 0;
pub const CMD_MEM_SPACE: u16 = 1 << 1;
pub const CMD_BUS_MASTER: u16 = 1 << 2;
pub const CMD_INTX_DISABLE: u16 = 1 << 10;

// ── Decoded device record ───────────────────────────────────────────────────

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BarKind {
    /// Unimplemented BAR (or the upper half of a 64-bit BAR).
    None,
    Io,
    Mmio32,
    Mmio64,
}

#[derive(Debug, Clone, Copy)]
pub struct Bar {
    pub kind: BarKind,
    /// Physical (MMIO) or port (I/O) base address.
    pub base: u64,
    /// Decoded size in bytes (0 if unimplemented).
    pub size: u64,
    pub prefetchable: bool,
}

impl Bar {
    const EMPTY: Bar = Bar { kind: BarKind::None, base: 0, size: 0, prefetchable: false };

    pub fn is_mmio(&self) -> bool {
        matches!(self.kind, BarKind::Mmio32 | BarKind::Mmio64)
    }
}

#[derive(Debug, Clone, Copy)]
pub struct PciDevice {
    pub bus: u8,
    pub dev: u8,
    pub func: u8,
    pub vendor: u16,
    pub device: u16,
    pub class: u8,
    pub subclass: u8,
    pub prog_if: u8,
    pub revision: u8,
    /// Header type with the multi-function bit masked off (0 = device, 1 = bridge).
    pub header_type: u8,
    pub irq_line: u8,
    pub irq_pin: u8,
    pub bars: [Bar; 6],
}

impl PciDevice {
    pub fn read32(&self, off: u8) -> u32 {
        config_read32(self.bus, self.dev, self.func, off)
    }
    pub fn write32(&self, off: u8, v: u32) {
        config_write32(self.bus, self.dev, self.func, off, v)
    }
    pub fn read16(&self, off: u8) -> u16 {
        config_read16(self.bus, self.dev, self.func, off)
    }
    pub fn read8(&self, off: u8) -> u8 {
        config_read8(self.bus, self.dev, self.func, off)
    }

    pub fn command(&self) -> u16 {
        self.read16(0x04)
    }

    /// Write the command register (the status half of the dword is written as
    /// zero, which is a no-op for its RW1C bits).
    pub fn set_command(&self, cmd: u16) {
        self.write32(0x04, cmd as u32);
    }

    /// Turn on decoding / bus mastering. Bits already set stay set.
    pub fn enable(&self, mem: bool, io: bool, bus_master: bool) {
        let mut cmd = self.command();
        if mem {
            cmd |= CMD_MEM_SPACE;
        }
        if io {
            cmd |= CMD_IO_SPACE;
        }
        if bus_master {
            cmd |= CMD_BUS_MASTER;
        }
        self.set_command(cmd);
    }

    /// Find a capability in the standard capability list. Returns its offset.
    pub fn find_capability(&self, cap_id: u8) -> Option<u8> {
        let status = self.read16(0x06);
        if status & 0x10 == 0 {
            return None;
        }
        let mut ptr = self.read8(if self.header_type == 2 { 0x14 } else { 0x34 }) & 0xFC;
        let mut guard = 0;
        while ptr != 0 && guard < 48 {
            guard += 1;
            if self.read8(ptr) == cap_id {
                return Some(ptr);
            }
            ptr = self.read8(ptr + 1) & 0xFC;
        }
        None
    }

    /// The (class, subclass, prog-if) triple as one `0xCCSSPP` value.
    pub fn class_code(&self) -> u32 {
        ((self.class as u32) << 16) | ((self.subclass as u32) << 8) | self.prog_if as u32
    }
}

// ── Scan ────────────────────────────────────────────────────────────────────

static DEVICES: Mutex<Option<Vec<PciDevice>>> = Mutex::new(None);

/// Size and decode the BARs of one function. Decoding is disabled while the
/// all-ones probe is in place (so the device never answers at a bogus
/// address) and interrupts are off (so no handler touches it meanwhile).
fn read_bars(bus: u8, dev: u8, func: u8, count: usize) -> [Bar; 6] {
    let mut bars = [Bar::EMPTY; 6];
    x86_64::instructions::interrupts::without_interrupts(|| {
        let cmd = config_read16(bus, dev, func, 0x04);
        config_write32(bus, dev, func, 0x04, (cmd & !(CMD_IO_SPACE | CMD_MEM_SPACE)) as u32);

        let mut i = 0;
        while i < count {
            let off = 0x10 + (i as u8) * 4;
            let orig = config_read32(bus, dev, func, off);
            config_write32(bus, dev, func, off, 0xFFFF_FFFF);
            let probe = config_read32(bus, dev, func, off);
            config_write32(bus, dev, func, off, orig);

            if orig & 0x1 != 0 {
                // I/O BAR: base in bits [31:2].
                let mask = probe & 0xFFFF_FFFC;
                if mask != 0 {
                    let size = (!mask).wrapping_add(1) & 0xFFFF;
                    bars[i] = Bar { kind: BarKind::Io, base: (orig & 0xFFFF_FFFC) as u64, size: size as u64, prefetchable: false };
                }
                i += 1;
                continue;
            }
            let prefetchable = orig & 0x8 != 0;
            let is64 = (orig >> 1) & 0x3 == 0x2;
            if is64 && i + 1 < count {
                let off_hi = off + 4;
                let orig_hi = config_read32(bus, dev, func, off_hi);
                config_write32(bus, dev, func, off_hi, 0xFFFF_FFFF);
                let probe_hi = config_read32(bus, dev, func, off_hi);
                config_write32(bus, dev, func, off_hi, orig_hi);
                let mask = ((probe_hi as u64) << 32) | (probe & 0xFFFF_FFF0) as u64;
                if mask != 0 {
                    bars[i] = Bar {
                        kind: BarKind::Mmio64,
                        base: ((orig_hi as u64) << 32) | (orig & 0xFFFF_FFF0) as u64,
                        size: (!mask).wrapping_add(1),
                        prefetchable,
                    };
                }
                i += 2; // the upper half stays BarKind::None
            } else {
                let mask = probe & 0xFFFF_FFF0;
                if mask != 0 {
                    bars[i] = Bar {
                        kind: BarKind::Mmio32,
                        base: (orig & 0xFFFF_FFF0) as u64,
                        size: (!mask).wrapping_add(1) as u64,
                        prefetchable,
                    };
                }
                i += 1;
            }
        }
        config_write32(bus, dev, func, 0x04, cmd as u32);
    });
    bars
}

fn probe_function(bus: u8, dev: u8, func: u8, out: &mut Vec<PciDevice>, visited: &mut [bool; 256]) {
    let id = config_read32(bus, dev, func, 0x00);
    let vendor = (id & 0xFFFF) as u16;
    if vendor == 0xFFFF {
        return;
    }
    let class_reg = config_read32(bus, dev, func, 0x08);
    let header_type = config_read8(bus, dev, func, 0x0E) & 0x7F;
    let intr = config_read32(bus, dev, func, 0x3C);
    let bar_count = match header_type {
        0 => 6,
        1 => 2,
        _ => 0,
    };
    let d = PciDevice {
        bus,
        dev,
        func,
        vendor,
        device: (id >> 16) as u16,
        class: (class_reg >> 24) as u8,
        subclass: (class_reg >> 16) as u8,
        prog_if: (class_reg >> 8) as u8,
        revision: class_reg as u8,
        header_type,
        irq_line: intr as u8,
        irq_pin: (intr >> 8) as u8,
        bars: read_bars(bus, dev, func, bar_count),
    };
    out.push(d);

    // PCI-to-PCI bridge: recurse into its secondary bus.
    if header_type == 1 && d.class == 0x06 && d.subclass == 0x04 {
        let secondary = config_read8(bus, dev, func, 0x19);
        if secondary != 0 && !visited[secondary as usize] {
            scan_bus(secondary, out, visited);
        }
    }
}

fn scan_bus(bus: u8, out: &mut Vec<PciDevice>, visited: &mut [bool; 256]) {
    if visited[bus as usize] {
        return;
    }
    visited[bus as usize] = true;
    for dev in 0u8..32 {
        if config_read16(bus, dev, 0, 0x00) == 0xFFFF {
            continue;
        }
        let multi = config_read8(bus, dev, 0, 0x0E) & 0x80 != 0;
        let funcs = if multi { 8 } else { 1 };
        for func in 0..funcs {
            probe_function(bus, dev, func, out, visited);
        }
    }
}

fn scan() -> Vec<PciDevice> {
    let mut out = Vec::new();
    let mut visited = [false; 256];
    // A multi-function host bridge at 00:00.0 means one host controller per
    // function, each owning the bus numbered after its function.
    if config_read8(0, 0, 0, 0x0E) & 0x80 == 0 {
        scan_bus(0, &mut out, &mut visited);
    } else {
        for func in 0u8..8 {
            if config_read16(0, 0, func, 0x00) != 0xFFFF {
                scan_bus(func, &mut out, &mut visited);
            }
        }
    }
    out
}

fn ensure_scanned() {
    let mut guard = DEVICES.lock();
    if guard.is_none() {
        *guard = Some(scan());
    }
}

/// Enumerate the bus (once) and log every function on serial.
pub fn init() {
    let fresh = DEVICES.lock().is_none();
    ensure_scanned();
    if !fresh {
        return;
    }
    let list = devices();
    crate::serial_println!("[pci] {} function(s) found", list.len());
    for d in &list {
        crate::serial_println!(
            "[pci] {:02x}:{:02x}.{} {:04x}:{:04x} class {:02x}.{:02x}.{:02x} irq {}",
            d.bus, d.dev, d.func, d.vendor, d.device, d.class, d.subclass, d.prog_if, d.irq_line
        );
        for (i, b) in d.bars.iter().enumerate() {
            if b.kind != BarKind::None {
                crate::serial_println!(
                    "[pci]     BAR{} {:?} base={:#x} size={:#x}{}",
                    i, b.kind, b.base, b.size, if b.prefetchable { " pf" } else { "" }
                );
            }
        }
    }
}

/// Snapshot of every discovered function.
/// Set the PCI "Interrupt Disable" bit (command bit 10) on every function
/// sharing INTx `line` except `keep` (bus, dev, func). Every other driver here
/// is polled and never acknowledges its device's INTx, so on a shared
/// level-triggered line a pending interrupt from one of them (virtio-gpu,
/// AC97, xHCI, ...) would keep the line asserted forever once the owner routes
/// it — an interrupt storm that starves the whole system.
pub fn disable_intx_on_line(line: u8, keep: (u8, u8, u8)) -> usize {
    let mut n = 0;
    for d in devices() {
        if d.irq_line == line && d.irq_pin != 0 && (d.bus, d.dev, d.func) != keep {
            let cmd = d.command();
            if cmd & (1 << 10) == 0 {
                d.set_command(cmd | (1 << 10));
                n += 1;
            }
        }
    }
    n
}

pub fn devices() -> Vec<PciDevice> {
    ensure_scanned();
    DEVICES.lock().as_ref().cloned().unwrap_or_default()
}

/// First function matching `pred`.
pub fn find(pred: impl Fn(&PciDevice) -> bool) -> Option<PciDevice> {
    ensure_scanned();
    DEVICES.lock().as_ref().and_then(|v| v.iter().find(|d| pred(d)).copied())
}

/// All functions with the given class/subclass/prog-if (`None` = any prog-if).
pub fn find_all_class(class: u8, subclass: u8, prog_if: Option<u8>) -> Vec<PciDevice> {
    devices()
        .into_iter()
        .filter(|d| d.class == class && d.subclass == subclass && prog_if.map_or(true, |p| d.prog_if == p))
        .collect()
}

/// First function with the given vendor/device ID.
pub fn find_by_id(vendor: u16, device: u16) -> Option<PciDevice> {
    find(|d| d.vendor == vendor && d.device == device)
}
