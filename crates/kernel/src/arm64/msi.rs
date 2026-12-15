//! PCI device interrupts: MSI-X / MSI through the GIC's MSI controller, or
//! INTx through the DTB's `interrupt-map`, plus the interrupt-assisted wait
//! the drivers use for completions.
//!
//! - **GICv2m** (`arm,gic-v2m-frame`, QEMU `virt` with GICv2): a message
//!   (address = frame + MSI_SETSPI_NS, data = INTID) sets an SPI from the
//!   range MSI_TYPER reports. Edge-triggered.
//! - **GICv3 ITS** (`arm,gic-v3-its`): LPIs. On first use the ITS gets flat
//!   device/collection tables and a command queue, the redistributor an LPI
//!   configuration + pending table; then collection 0 is mapped to this
//!   CPU (MAPC). Each device gets an ITT (MAPD) and its event 0 is mapped to
//!   a fresh LPI (MAPTI) and enabled (INV). Device IDs come from the PCIe
//!   host's `msi-map`; the message is address = GITS_TRANSLATER, data = 0.
//! - **INTx**: the SPI `arm64::pci` wrote to the Interrupt Line register
//!   (level-triggered; the handler must make the device drop the line).
//!
//! [`attach`] tries MSI-X, then MSI, then INTx, programs the function's
//! capability and registers the handler with `arm64::gic`. [`wait`] sleeps
//! in WFI between checks of a completion condition (an interrupt from the
//! device ends the sleep), bounded by the generic counter; without an
//! interrupt it spins on the counter.

use spin::Mutex;

use crate::drivers::pci::PciDevice;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Mode {
    MsiX,
    Msi,
    Intx,
}

#[derive(Clone, Copy, Debug)]
pub struct Irq {
    pub mode: Mode,
    pub intid: u32,
}

const CAP_MSI: u8 = 0x05;
const CAP_MSIX: u8 = 0x11;

// GICv2m.
const V2M_MSI_TYPER: usize = 0x008;
const V2M_MSI_SETSPI_NS: u64 = 0x040;

// ITS.
const GITS_CTLR: usize = 0x000;
const GITS_TYPER: usize = 0x008;
const GITS_CBASER: usize = 0x080;
const GITS_CWRITER: usize = 0x088;
const GITS_CREADR: usize = 0x090;
const GITS_BASER: usize = 0x100;
const GITS_TRANSLATER: u64 = 0x1_0040;
// Redistributor LPI registers.
const GICR_CTLR: usize = 0x000;
const GICR_TYPER: usize = 0x008;
const GICR_PROPBASER: usize = 0x070;
const GICR_PENDBASER: usize = 0x078;

/// LPI INTIDs 8192 .. 2^LPI_ID_BITS.
const LPI_ID_BITS: u64 = 14;
const LPI_BASE: u32 = 8192;
const LPI_PRIO: u8 = 0xa0;
/// Inner-shareable, inner write-back read/write-allocate table attributes.
const TABLE_ATTRS: u64 = (0b111 << 59) | (1 << 10);
const PROP_ATTRS: u64 = (0b111 << 7) | (1 << 10);
const CMDQ_BYTES: u64 = 4096;

struct Its {
    base: usize,
    cmdq: u64,
    cwriter: u64,
    /// Collection target field (RDbase or processor number, already << 16).
    rdbase: u64,
    prop: u64,
    next_lpi: u32,
}

struct State {
    v2m_next: u32,
    v2m_end: u32,
    its: Option<Its>,
    its_failed: bool,
}

static STATE: Mutex<State> = Mutex::new(State { v2m_next: 0, v2m_end: 0, its: None, its_failed: false });

fn rd32(pa: usize, off: usize) -> u32 {
    unsafe { crate::drivers::mmio::read((super::phys_to_virt(pa) + off) as *const u32) }
}

fn rd64(pa: usize, off: usize) -> u64 {
    unsafe { crate::drivers::mmio::read((super::phys_to_virt(pa) + off) as *const u64) }
}

fn wr64(pa: usize, off: usize, v: u64) {
    unsafe { crate::drivers::mmio::write((super::phys_to_virt(pa) + off) as *mut u64, v) }
}

fn wr32(pa: usize, off: usize, v: u32) {
    unsafe { crate::drivers::mmio::write((super::phys_to_virt(pa) + off) as *mut u32, v) }
}

/// Zeroed contiguous memory aligned to `align` (power of two ≥ 4 KiB).
fn dma(bytes: u64, align: u64) -> Option<(u64, u64)> {
    let pages = ((bytes + align - 1) / 4096 + (align / 4096) - 1) as usize;
    let (phys, _) = crate::kernel::memory::alloc_dma(pages.max(1))?;
    let p = (phys + align - 1) & !(align - 1);
    Some((p, super::phys_to_virt(p as usize) as u64))
}

impl Its {
    fn init(base: usize) -> Option<Its> {
        let typer = rd64(base, GITS_TYPER);
        let pta = typer & (1 << 19) != 0;
        let rd = super::gic::redistributor();
        if rd == 0 || rd32(rd, GICR_TYPER) & 1 == 0 {
            crate::serial_println!("[msi] ITS: redistributor has no LPI support");
            return None;
        }

        // Device and collection tables: flat, sized for device IDs < 4096.
        for n in 0..8 {
            let off = GITS_BASER + n * 8;
            let v = rd64(base, off);
            let ty = (v >> 56) & 7;
            let esz = ((v >> 48) & 0x1f) + 1;
            let ids: u64 = match ty {
                1 => 4096, // devices
                4 => 64,   // collections
                0 => continue,
                _ => 64,
            };
            let pages = ((ids * esz + 4095) / 4096).clamp(1, 256);
            let (phys, _) = dma(pages * 4096, 4096)?;
            let keep = v & (0x7 << 56 | 0x1f << 48); // Type, Entry_Size (RO)
            wr64(base, off, keep | (1 << 63) | TABLE_ATTRS | phys | (pages - 1));
        }

        let (cmdq, _) = dma(CMDQ_BYTES, 4096)?;
        wr64(base, GITS_CBASER, (1 << 63) | TABLE_ATTRS | cmdq | (CMDQ_BYTES / 4096 - 1));
        wr64(base, GITS_CWRITER, 0);

        // Redistributor: LPI configuration + pending tables, then LPIs on.
        let prop_bytes = (1u64 << LPI_ID_BITS) - LPI_BASE as u64;
        let (prop, _) = dma(prop_bytes, 4096)?;
        let (pend, _) = dma((1u64 << LPI_ID_BITS) / 8, 0x1_0000)?;
        wr64(rd, GICR_PROPBASER, prop | PROP_ATTRS | (LPI_ID_BITS - 1));
        wr64(rd, GICR_PENDBASER, (1 << 62) | PROP_ATTRS | pend);
        wr32(rd, GICR_CTLR, rd32(rd, GICR_CTLR) | 1);

        wr32(base, GITS_CTLR, rd32(base, GITS_CTLR) | 1);

        let rdbase = if pta {
            rd as u64 & 0x000f_ffff_ffff_0000
        } else {
            ((rd64(rd, GICR_TYPER) >> 8) & 0xffff) << 16
        };
        let mut its = Its { base, cmdq, cwriter: 0, rdbase, prop: super::phys_to_virt(prop as usize) as u64, next_lpi: LPI_BASE };
        its.command([0x09, 0, (1 << 63) | rdbase, 0]); // MAPC collection 0 → this CPU
        its.command([0x05, 0, rdbase, 0]); // SYNC
        if !its.drain() {
            crate::serial_println!("[msi] ITS: command queue stalled");
            return None;
        }
        crate::serial_println!("[msi] ITS {:#x} up (PTA={}, LPIs {}..{})", base, pta, LPI_BASE, 1u32 << LPI_ID_BITS);
        Some(its)
    }

    fn command(&mut self, cmd: [u64; 4]) {
        let slot = super::phys_to_virt((self.cmdq + self.cwriter) as usize) as *mut u64;
        for (i, w) in cmd.iter().enumerate() {
            unsafe { core::ptr::write_volatile(slot.add(i), *w) };
        }
        self.cwriter = (self.cwriter + 32) % CMDQ_BYTES;
        unsafe { core::arch::asm!("dsb ish", options(nostack)) };
        wr64(self.base, GITS_CWRITER, self.cwriter);
    }

    fn drain(&self) -> bool {
        for _ in 0..1_000_000 {
            if rd64(self.base, GITS_CREADR) & 0xf_ffe0 == self.cwriter {
                return true;
            }
            core::hint::spin_loop();
        }
        false
    }

    /// Map (device, event 0) to a new LPI and enable it.
    fn map(&mut self, devid: u32) -> Option<u32> {
        let lpi = self.next_lpi;
        if lpi >= 1 << LPI_ID_BITS {
            return None;
        }
        let (itt, _) = dma(4096, 4096)?;
        // MAPD: ITT for 2 event IDs (Size = bits - 1 = 0).
        self.command([0x08 | (devid as u64) << 32, 0, (1 << 63) | itt, 0]);
        // MAPTI: event 0 → LPI, collection 0.
        self.command([0x0a | (devid as u64) << 32, (lpi as u64) << 32, 0, 0]);
        unsafe { core::ptr::write_volatile((self.prop + (lpi - LPI_BASE) as u64) as *mut u8, LPI_PRIO | 1) };
        unsafe { core::arch::asm!("dsb ish", options(nostack)) };
        self.command([0x0c | (devid as u64) << 32, 0, 0, 0]); // INV
        self.command([0x05, 0, self.rdbase, 0]); // SYNC
        if !self.drain() {
            return None;
        }
        self.next_lpi += 1;
        Some(lpi)
    }
}

/// A message (doorbell address, data, INTID) for `d`, registering `handler`.
fn message(d: &PciDevice, name: &'static str, handler: fn()) -> Option<(u64, u32, u32)> {
    let p = super::platform::get();
    let mut st = STATE.lock();
    if p.gic.v2m != 0 {
        if st.v2m_end == 0 {
            let t = rd32(p.gic.v2m as usize, V2M_MSI_TYPER);
            st.v2m_next = (t >> 16) & 0x3ff;
            st.v2m_end = st.v2m_next + (t & 0x3ff);
        }
        if st.v2m_next >= st.v2m_end {
            return None;
        }
        let intid = st.v2m_next;
        st.v2m_next += 1;
        super::gic::register(intid, true, name, handler);
        return Some((p.gic.v2m + V2M_MSI_SETSPI_NS, intid, intid));
    }
    if p.gic.its != 0 && !st.its_failed {
        if st.its.is_none() {
            st.its = Its::init(p.gic.its as usize);
            st.its_failed = st.its.is_none();
        }
        let its = st.its.as_mut()?;
        let pci = p.pci.as_ref()?;
        let rid = ((d.bus as u32) << 8) | ((d.dev as u32) << 3) | d.func as u32;
        let devid = rid.wrapping_sub(pci.msi_rid_base).wrapping_add(pci.msi_base);
        let lpi = its.map(devid)?;
        super::gic::set_handler(lpi, name, handler);
        return Some((p.gic.its + GITS_TRANSLATER, 0, lpi));
    }
    None
}

/// Program vector 0 of `d`'s MSI-X table and enable MSI-X (other vectors
/// stay masked).
fn enable_msix(d: &PciDevice, cap: u8, addr: u64, data: u32) -> bool {
    let table = d.read32(cap + 4);
    let bar = d.bars.get((table & 7) as usize).copied();
    let Some(bar) = bar.filter(|b| b.is_mmio() && b.base != 0) else { return false };
    let entry = super::phys_to_virt((bar.base + (table & !7) as u64) as usize) as u64;
    let ctrl = d.read32(cap);
    // Enable + function mask while programming.
    d.write32(cap, ctrl | (1 << 31) | (1 << 30));
    unsafe {
        crate::drivers::mmio::write(entry as *mut u32, addr as u32);
        crate::drivers::mmio::write((entry + 4) as *mut u32, (addr >> 32) as u32);
        crate::drivers::mmio::write((entry + 8) as *mut u32, data);
        crate::drivers::mmio::write((entry + 12) as *mut u32, 0); // unmask
    }
    d.write32(cap, (d.read32(cap) | (1 << 31)) & !(1 << 30));
    true
}

fn enable_msi(d: &PciDevice, cap: u8, addr: u64, data: u32) {
    let ctrl = d.read32(cap) >> 16;
    let is64 = ctrl & (1 << 7) != 0;
    d.write32(cap + 4, addr as u32);
    if is64 {
        d.write32(cap + 8, (addr >> 32) as u32);
        d.write32(cap + 12, data & 0xffff);
    } else {
        d.write32(cap + 8, data & 0xffff);
    }
    // One message (MME = 0), enable.
    let c = (ctrl & !(0x7 << 4)) | 1;
    d.write32(cap, (d.read32(cap) & 0xffff) | (c << 16));
}

/// Give PCI function `d` an interrupt delivered to `handler` (IRQ context;
/// EOId after it returns): MSI-X vector 0, else MSI, else (if `intx`) its
/// INTx line. MSI modes set the function's INTx-disable bit; INTx clears it.
pub fn attach(d: &PciDevice, name: &'static str, intx: bool, handler: fn()) -> Option<Irq> {
    if !enabled() {
        return None;
    }
    let msix = d.find_capability(CAP_MSIX);
    let msi = d.find_capability(CAP_MSI);
    if msix.is_some() || msi.is_some() {
        if let Some((addr, data, intid)) = message(d, name, handler) {
            let mode = match msix {
                Some(cap) if enable_msix(d, cap, addr, data) => Some(Mode::MsiX),
                _ => msi.map(|cap| {
                    enable_msi(d, cap, addr, data);
                    Mode::Msi
                }),
            };
            if let Some(mode) = mode {
                d.set_command(d.command() | crate::drivers::pci::CMD_INTX_DISABLE | crate::drivers::pci::CMD_BUS_MASTER);
                crate::serial_println!(
                    "[msi] {:02x}:{:02x}.{} {}: {:?} -> INTID {}",
                    d.bus, d.dev, d.func, name, mode, intid
                );
                return Some(Irq { mode, intid });
            }
        }
    }
    let line = crate::drivers::pci::config_read8(d.bus, d.dev, d.func, 0x3c);
    if intx && d.irq_pin != 0 && line != 0xff {
        let intid = 32 + line as u32;
        if super::gic::register(intid, false, name, handler) {
            d.set_command(d.command() & !crate::drivers::pci::CMD_INTX_DISABLE);
            crate::serial_println!("[msi] {:02x}:{:02x}.{} {}: INTx -> INTID {}", d.bus, d.dev, d.func, name, intid);
            return Some(Irq { mode: Mode::Intx, intid });
        }
    }
    None
}

/// Device interrupts are on unless the command line (DTB bootargs) says
/// `devirq=off`, which leaves every device polled as before (A/B testing).
pub fn enabled() -> bool {
    !super::platform::get().cmdline.split_whitespace().any(|t| t == "devirq=off")
}

/// Wait up to `ms` milliseconds for `cond`. With `irq` (the device will
/// interrupt on completion) the CPU sleeps in WFI between checks; IRQs are
/// masked across check + WFI so a completion interrupt cannot slip in
/// between them (a pending interrupt still ends WFI, and is taken once they
/// are unmasked again). Without `irq`, a spin on the generic counter.
pub fn wait(ms: u32, irq: bool, mut cond: impl FnMut() -> bool) -> bool {
    let deadline = super::cpu::counter() + super::cpu::counter_freq() * ms as u64 / 1000;
    loop {
        if cond() {
            return true;
        }
        if super::cpu::counter() >= deadline {
            return cond();
        }
        if irq {
            let was = super::cpu::interrupts_enabled();
            super::cpu::disable_interrupts();
            let done = cond();
            if !done {
                super::cpu::wfi();
            }
            if was {
                super::cpu::enable_interrupts();
            }
            if done {
                return true;
            }
        } else {
            core::hint::spin_loop();
        }
    }
}
