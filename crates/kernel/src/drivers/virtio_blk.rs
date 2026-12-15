//! virtio-blk over the modern (virtio 1.x) PCI transport — polled, one
//! request in flight.
//!
//! Matches 1af4:1042 (modern-only) and the transitional 1af4:1001 (QEMU's
//! default `virtio-blk-pci`, which also carries the modern capabilities). The
//! vendor capabilities locate the common / notify / device config windows;
//! initialization follows virtio 1.2 §3.1.1 (reset, ACKNOWLEDGE, DRIVER,
//! feature negotiation with VERSION_1 required, FEATURES_OK, queue 0 setup,
//! DRIVER_OK). Requests are a 3-descriptor chain: 16-byte header (type,
//! sector), a data buffer, and a 1-byte status. Disks register as `vd<a..>`.

use alloc::format;
use alloc::string::String;
use alloc::sync::Arc;
use spin::Mutex;

use crate::drivers::blockdev::{self, ascii_field, check_io, r32, w32, wait_until, BlockDevice, BlockError, SECTOR_SIZE};
use crate::drivers::pci::{self, PciDevice};

const CAP_VENDOR: u8 = 0x09;
const CFG_COMMON: u8 = 1;
const CFG_NOTIFY: u8 = 2;
const CFG_ISR: u8 = 3;
const CFG_DEVICE: u8 = 4;

// Common configuration offsets.
const C_DFSELECT: u64 = 0x00;
const C_DF: u64 = 0x04;
const C_GFSELECT: u64 = 0x08;
const C_GF: u64 = 0x0C;
const C_MSIX_CONFIG: u64 = 0x10;
const C_STATUS: u64 = 0x14;
const C_Q_SELECT: u64 = 0x16;
const C_Q_SIZE: u64 = 0x18;
const C_Q_MSIX: u64 = 0x1A;
const C_Q_ENABLE: u64 = 0x1C;
const C_Q_NOTIFY_OFF: u64 = 0x1E;
const C_Q_DESC: u64 = 0x20;
const C_Q_DRIVER: u64 = 0x28;
const C_Q_DEVICE: u64 = 0x30;

const S_ACK: u8 = 1;
const S_DRIVER: u8 = 2;
const S_DRIVER_OK: u8 = 4;
const S_FEATURES_OK: u8 = 8;

const F_RO: u32 = 1 << 5;
const F_FLUSH: u32 = 1 << 9;
const F_VERSION_1_HI: u32 = 1 << 0; // bit 32

const T_IN: u32 = 0;
const T_OUT: u32 = 1;
const T_FLUSH: u32 = 4;
const T_GET_ID: u32 = 8;

const QSIZE: u16 = 16;
const DESC_F_NEXT: u16 = 1;
const DESC_F_WRITE: u16 = 2;
const BOUNCE_PAGES: usize = 8;
const MAX_SECTORS_PER_REQ: usize = BOUNCE_PAGES * 4096 / SECTOR_SIZE;

unsafe fn r8(a: u64) -> u8 {
    crate::drivers::mmio::read(a as *const u8)
}
unsafe fn w8(a: u64, v: u8) {
    crate::drivers::mmio::write(a as *mut u8, v)
}
unsafe fn r16(a: u64) -> u16 {
    crate::drivers::mmio::read(a as *const u16)
}
unsafe fn w16(a: u64, v: u16) {
    crate::drivers::mmio::write(a as *mut u16, v)
}

struct Vq {
    /// Ring page: descriptors @0, avail @0x400, used @0x800.
    ring_virt: u64,
    /// Request header (16 B) @0, status byte @16, GET_ID buffer @64.
    hdr_virt: u64,
    hdr_phys: u64,
    buf_virt: u64,
    buf_phys: u64,
    notify: u64,
    avail_idx: u16,
    last_used: u16,
    wedged: bool,
    /// The device interrupts on completion (aarch64: MSI-X/MSI/INTx through
    /// the GIC); the wait sleeps instead of spinning.
    irq: bool,
}

/// ISR-status registers of devices on INTx (reading one deasserts it).
#[cfg(target_arch = "aarch64")]
static INTX_ISR: [core::sync::atomic::AtomicU64; 4] = [const { core::sync::atomic::AtomicU64::new(0) }; 4];

/// Completion interrupt: nothing to do but wake the waiter (`wait` re-checks
/// the used ring); on INTx, reading ISR status drops the line.
#[cfg(target_arch = "aarch64")]
fn on_irq() {
    for a in INTX_ISR.iter() {
        let isr = a.load(core::sync::atomic::Ordering::Relaxed);
        if isr != 0 {
            unsafe { r8(isr) };
        }
    }
}

/// Wait for the used ring to move past `last`.
fn wait_used(used: u64, last: u16, irq: bool) -> bool {
    #[cfg(target_arch = "aarch64")]
    {
        crate::arm64::msi::wait(5000, irq, || unsafe { r16(used + 2) } != last)
    }
    #[cfg(not(target_arch = "aarch64"))]
    {
        let _ = irq;
        wait_until(5000, || unsafe { r16(used + 2) } != last)
    }
}

impl Vq {
    /// Run one request: `data` = (phys, len, device_writes) or None.
    fn request(&mut self, rtype: u32, sector: u64, data: Option<(u64, u32, bool)>) -> Result<(), BlockError> {
        if self.wedged {
            return Err(BlockError::NoDevice);
        }
        unsafe {
            let h = self.hdr_virt;
            w32(h, rtype);
            w32(h + 4, 0);
            crate::drivers::mmio::write((h + 8) as *mut u64, sector);
            w8(h + 16, 0xFF);

            let desc = self.ring_virt;
            let set = |i: u64, addr: u64, len: u32, flags: u16, next: u16| {
                let d = desc + i * 16;
                crate::drivers::mmio::write(d as *mut u64, addr);
                w32(d + 8, len);
                w16(d + 12, flags);
                w16(d + 14, next);
            };
            set(0, self.hdr_phys, 16, DESC_F_NEXT, 1);
            let status_desc = match data {
                Some((phys, len, dev_writes)) => {
                    set(1, phys, len, DESC_F_NEXT | if dev_writes { DESC_F_WRITE } else { 0 }, 2);
                    2
                }
                None => 1,
            };
            set(status_desc, self.hdr_phys + 16, 1, DESC_F_WRITE, 0);

            let avail = self.ring_virt + 0x400;
            w16(avail + 4 + (self.avail_idx % QSIZE) as u64 * 2, 0);
            core::sync::atomic::fence(core::sync::atomic::Ordering::SeqCst);
            self.avail_idx = self.avail_idx.wrapping_add(1);
            w16(avail + 2, self.avail_idx);
            core::sync::atomic::fence(core::sync::atomic::Ordering::SeqCst);
            w16(self.notify, 0);

            let used = self.ring_virt + 0x800;
            let last = self.last_used;
            if !wait_used(used, last, self.irq) {
                self.wedged = true; // request still owned by the device
                crate::serial_println!("[virtio-blk] request timed out; device disabled");
                return Err(BlockError::Timeout);
            }
            core::sync::atomic::fence(core::sync::atomic::Ordering::SeqCst);
            self.last_used = last.wrapping_add(1);
            match r8(h + 16) {
                0 => Ok(()),
                _ => Err(BlockError::Io),
            }
        }
    }
}

pub struct VirtioBlk {
    name: String,
    model: String,
    sectors: u64,
    ro: bool,
    has_flush: bool,
    vq: Mutex<Vq>,
}

impl BlockDevice for VirtioBlk {
    fn name(&self) -> &str {
        &self.name
    }
    fn model(&self) -> &str {
        &self.model
    }
    fn sector_count(&self) -> u64 {
        self.sectors
    }
    fn read_only(&self) -> bool {
        self.ro
    }
    fn read_sectors(&self, lba: u64, count: usize, buf: &mut [u8]) -> Result<(), BlockError> {
        check_io(self.sectors, lba, count, buf.len())?;
        let mut q = self.vq.lock();
        let mut done = 0;
        while done < count {
            let n = (count - done).min(MAX_SECTORS_PER_REQ);
            let (phys, virt) = (q.buf_phys, q.buf_virt);
            q.request(T_IN, lba + done as u64, Some((phys, (n * SECTOR_SIZE) as u32, true)))?;
            unsafe {
                core::ptr::copy_nonoverlapping(virt as *const u8, buf[done * SECTOR_SIZE..].as_mut_ptr(), n * SECTOR_SIZE);
            }
            done += n;
        }
        Ok(())
    }
    fn write_sectors(&self, lba: u64, count: usize, buf: &[u8]) -> Result<(), BlockError> {
        if self.ro {
            return Err(BlockError::ReadOnly);
        }
        check_io(self.sectors, lba, count, buf.len())?;
        let mut q = self.vq.lock();
        let mut done = 0;
        while done < count {
            let n = (count - done).min(MAX_SECTORS_PER_REQ);
            let (phys, virt) = (q.buf_phys, q.buf_virt);
            unsafe {
                core::ptr::copy_nonoverlapping(buf[done * SECTOR_SIZE..].as_ptr(), virt as *mut u8, n * SECTOR_SIZE);
            }
            q.request(T_OUT, lba + done as u64, Some((phys, (n * SECTOR_SIZE) as u32, false)))?;
            done += n;
        }
        Ok(())
    }
    fn flush(&self) -> Result<(), BlockError> {
        if !self.has_flush {
            return Ok(()); // no volatile cache advertised
        }
        self.vq.lock().request(T_FLUSH, 0, None)
    }
}

struct Caps {
    common: u64,
    notify: u64,
    notify_mult: u32,
    device: u64,
    #[cfg_attr(not(target_arch = "aarch64"), allow(dead_code))]
    isr: u64,
}

/// Walk the vendor capabilities and map the windows they point at.
fn find_caps(d: &PciDevice) -> Option<Caps> {
    let mut ptr = d.find_capability(CAP_VENDOR)?;
    let (mut common, mut notify, mut device, mut isr, mut mult) = (0u64, 0u64, 0u64, 0u64, 0u32);
    let mut guard = 0;
    while ptr != 0 && guard < 48 {
        guard += 1;
        if d.read8(ptr) == CAP_VENDOR {
            let cfg_type = d.read8(ptr + 3);
            let bar_i = d.read8(ptr + 4) as usize;
            let off = d.read32(ptr + 8) as u64;
            let len = d.read32(ptr + 12) as u64;
            if bar_i < 6 && matches!(cfg_type, CFG_COMMON | CFG_NOTIFY | CFG_ISR | CFG_DEVICE) {
                let bar = d.bars[bar_i];
                if bar.is_mmio() && bar.base != 0 && off + len <= bar.size {
                    let base = blockdev::map_mmio(bar.base, bar.size.min(0x10_0000))?;
                    match cfg_type {
                        CFG_COMMON => common = base + off,
                        CFG_NOTIFY => {
                            notify = base + off;
                            mult = d.read32(ptr + 16);
                        }
                        CFG_ISR => isr = base + off,
                        _ => device = base + off,
                    }
                }
            }
        }
        ptr = d.read8(ptr + 1) & 0xFC;
    }
    if common == 0 || notify == 0 || device == 0 {
        return None;
    }
    Some(Caps { common, notify, notify_mult: mult, device, isr })
}

fn bring_up(d: &PciDevice, index: usize) -> Result<VirtioBlk, &'static str> {
    d.set_command(d.command() | pci::CMD_MEM_SPACE | pci::CMD_BUS_MASTER | pci::CMD_INTX_DISABLE);
    let caps = find_caps(d).ok_or("no modern virtio capabilities")?;
    let c = caps.common;
    unsafe {
        w8(c + C_STATUS, 0);
        if !wait_until(1000, || r8(c + C_STATUS) == 0) {
            return Err("reset timed out");
        }
        w8(c + C_STATUS, S_ACK);
        w8(c + C_STATUS, S_ACK | S_DRIVER);
        w32(c + C_DFSELECT, 0);
        let f_lo = r32(c + C_DF);
        w32(c + C_DFSELECT, 1);
        let f_hi = r32(c + C_DF);
        if f_hi & F_VERSION_1_HI == 0 {
            return Err("device lacks VIRTIO_F_VERSION_1");
        }
        let want_lo = f_lo & (F_RO | F_FLUSH);
        w32(c + C_GFSELECT, 0);
        w32(c + C_GF, want_lo);
        w32(c + C_GFSELECT, 1);
        w32(c + C_GF, F_VERSION_1_HI);
        w8(c + C_STATUS, S_ACK | S_DRIVER | S_FEATURES_OK);
        if r8(c + C_STATUS) & S_FEATURES_OK == 0 {
            return Err("FEATURES_OK rejected");
        }

        // Queue 0.
        w16(c + C_Q_SELECT, 0);
        let max = r16(c + C_Q_SIZE);
        if max == 0 {
            return Err("queue 0 unavailable");
        }
        if max < QSIZE {
            return Err("queue too small");
        }
        let (ring_phys, ring_virt) = blockdev::dma_alloc(1, false).ok_or("DMA alloc failed")?;
        let (hdr_phys, hdr_virt) = blockdev::dma_alloc(1, false).ok_or("DMA alloc failed")?;
        let (buf_phys, buf_virt) = blockdev::dma_alloc(BOUNCE_PAGES, false).ok_or("DMA alloc failed")?;
        w16(c + C_Q_SIZE, QSIZE);
        let irq = attach_irq(d, &caps, index);
        w16(c + C_Q_MSIX, if irq == Some(true) { 0 } else { 0xFFFF });
        w16(c + C_MSIX_CONFIG, 0xFFFF);
        // MSI-X: the device must have accepted vector 0 for the queue.
        let irq = match irq {
            Some(true) => r16(c + C_Q_MSIX) == 0,
            Some(false) => true,
            None => false,
        };
        crate::drivers::mmio::write((c + C_Q_DESC) as *mut u32, ring_phys as u32);
        crate::drivers::mmio::write((c + C_Q_DESC + 4) as *mut u32, (ring_phys >> 32) as u32);
        crate::drivers::mmio::write((c + C_Q_DRIVER) as *mut u32, (ring_phys + 0x400) as u32);
        crate::drivers::mmio::write((c + C_Q_DRIVER + 4) as *mut u32, ((ring_phys + 0x400) >> 32) as u32);
        crate::drivers::mmio::write((c + C_Q_DEVICE) as *mut u32, (ring_phys + 0x800) as u32);
        crate::drivers::mmio::write((c + C_Q_DEVICE + 4) as *mut u32, ((ring_phys + 0x800) >> 32) as u32);
        let noff = r16(c + C_Q_NOTIFY_OFF) as u64;
        w16(c + C_Q_ENABLE, 1);
        w8(c + C_STATUS, S_ACK | S_DRIVER | S_FEATURES_OK | S_DRIVER_OK);

        let capacity = crate::drivers::mmio::read(caps.device as *const u32) as u64
            | ((crate::drivers::mmio::read((caps.device + 4) as *const u32) as u64) << 32);
        let mut vq = Vq {
            ring_virt,
            hdr_virt,
            hdr_phys,
            buf_virt,
            buf_phys,
            notify: caps.notify + noff * caps.notify_mult as u64,
            avail_idx: 0,
            last_used: 0,
            wedged: false,
            irq,
        };
        // Device id string (serial=...), best effort.
        let id = if vq.request(T_GET_ID, 0, Some((hdr_phys + 64, 20, true))).is_ok() {
            ascii_field(core::slice::from_raw_parts((hdr_virt + 64) as *const u8, 20))
        } else {
            String::new()
        };
        let letter = (b'a' + (index as u8).min(25)) as char;
        Ok(VirtioBlk {
            name: format!("vd{}", letter),
            model: if id.is_empty() { String::from("virtio-blk") } else { format!("virtio-blk (id {})", id) },
            sectors: capacity,
            ro: want_lo & F_RO != 0,
            has_flush: want_lo & F_FLUSH != 0,
            vq: Mutex::new(vq),
        })
    }
}

/// Hook the device's interrupt: `Some(true)` = MSI-X (queue vector 0 must
/// be programmed), `Some(false)` = MSI/INTx, `None` = polled.
#[cfg(target_arch = "aarch64")]
fn attach_irq(d: &PciDevice, caps: &Caps, index: usize) -> Option<bool> {
    use crate::arm64::msi::{attach, Mode};
    let intx_ok = caps.isr != 0 && index < INTX_ISR.len();
    let irq = attach(d, "virtio-blk", intx_ok, on_irq)?;
    if irq.mode == Mode::Intx {
        INTX_ISR[index].store(caps.isr, core::sync::atomic::Ordering::Relaxed);
    }
    Some(irq.mode == Mode::MsiX)
}

#[cfg(not(target_arch = "aarch64"))]
fn attach_irq(_d: &PciDevice, _caps: &Caps, _index: usize) -> Option<bool> {
    None
}

/// Probe every virtio-blk function and register it.
pub fn init() {
    let mut index = 0;
    for d in pci::devices() {
        if d.vendor != 0x1AF4 {
            continue;
        }
        let is_blk = d.device == 0x1042 || (d.device == 0x1001 && (d.read32(0x2C) >> 16) == 2);
        if !is_blk {
            continue;
        }
        match bring_up(&d, index) {
            Ok(dev) => {
                index += 1;
                blockdev::register(Arc::new(dev));
            }
            Err(e) => crate::serial_println!("[virtio-blk] {:02x}:{:02x}.{}: {}", d.bus, d.dev, d.func, e),
        }
    }
}
