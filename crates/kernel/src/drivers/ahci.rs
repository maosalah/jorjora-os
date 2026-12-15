//! AHCI (SATA) host-bus-adapter driver — polled, one command slot per port.
//!
//! Bring-up (AHCI 1.3.1 §10): find every PCI function of class 01.06.01, map
//! ABAR (BAR5), set GHC.AE, HBA reset (GHC.HR), re-enable AHCI mode with
//! interrupts off. For each implemented port (PI): stop the command engine,
//! give it a command list (1 KiB) and received-FIS area (256 B), clear SERR,
//! spin it up, wait for a device (SSTS.DET = 3), and accept plain ATA disks
//! (signature 0x00000101; ATAPI is skipped). IDENTIFY DEVICE gives the LBA48
//! capacity and model string.
//!
//! I/O uses command slot 0: an H2D register FIS in the command table, one PRDT
//! entry per 4 KiB page of a contiguous 64 KiB DMA bounce buffer. Commands:
//! READ DMA EXT (0x25), WRITE DMA EXT (0x35), FLUSH CACHE EXT (0xEA). The
//! completion is polled on PxCI with PxIS.TFES / PxTFD.ERR as the error path.
//! Each registered disk is named `sata<N>` in discovery order.

use alloc::format;
use alloc::string::String;
use alloc::sync::Arc;
use spin::Mutex;

use crate::drivers::blockdev::{self, ata_string, check_io, delay_us, r32, w32, wait_until, BlockDevice, BlockError, SECTOR_SIZE};
use crate::drivers::pci;

// HBA (generic host control) registers.
const CAP: u64 = 0x00;
const GHC: u64 = 0x04;
const IS: u64 = 0x08;
const PI: u64 = 0x0C;
const GHC_HR: u32 = 1 << 0;
const GHC_IE: u32 = 1 << 1;
const GHC_AE: u32 = 1 << 31;
const CAP_S64A: u32 = 1 << 31;

// Port registers (offset from the port base 0x100 + 0x80 * n).
const P_CLB: u64 = 0x00;
const P_FB: u64 = 0x08;
const P_IS: u64 = 0x10;
const P_IE: u64 = 0x14;
const P_CMD: u64 = 0x18;
const P_TFD: u64 = 0x20;
const P_SIG: u64 = 0x24;
const P_SSTS: u64 = 0x28;
const P_SCTL: u64 = 0x2C;
const P_SERR: u64 = 0x30;
const P_CI: u64 = 0x38;

const CMD_ST: u32 = 1 << 0;
const CMD_SUD: u32 = 1 << 1;
const CMD_POD: u32 = 1 << 2;
const CMD_FRE: u32 = 1 << 4;
const CMD_FR: u32 = 1 << 14;
const CMD_CR: u32 = 1 << 15;
const IS_TFES: u32 = 1 << 30;
const TFD_ERR: u32 = 0x01;
const TFD_DRQ: u32 = 0x08;
const TFD_BSY: u32 = 0x80;

const SIG_ATA: u32 = 0x0000_0101;

const ATA_READ_DMA_EXT: u8 = 0x25;
const ATA_WRITE_DMA_EXT: u8 = 0x35;
const ATA_FLUSH_EXT: u8 = 0xEA;
const ATA_IDENTIFY: u8 = 0xEC;

/// DMA bounce buffer: 16 pages = 64 KiB = 128 sectors per command.
const BOUNCE_PAGES: usize = 16;
/// Command timeout (TCG emulation is slow; be generous).
const CMD_TIMEOUT_MS: u32 = 5000;

struct Port {
    /// Virtual address of this port's register block.
    regs: u64,
    /// Command list + received FIS page (virt; phys in `clb_phys`).
    clb_virt: u64,
    /// Command table page (CFIS at 0, PRDT at 0x80).
    ct_virt: u64,
    ct_phys: u64,
    buf_virt: u64,
    buf_phys: u64,
    /// Bounce-buffer size in sectors (the per-command transfer limit).
    max_sectors: usize,
}

impl Port {
    unsafe fn rd(&self, off: u64) -> u32 {
        r32(self.regs + off)
    }
    unsafe fn wr(&self, off: u64, v: u32) {
        w32(self.regs + off, v)
    }

    /// Issue one ATA command on slot 0 and poll for completion. `bytes` is the
    /// data length moved through the bounce buffer (0 for non-data commands).
    fn exec(&mut self, cmd: u8, lba: u64, sectors: u16, bytes: usize, write: bool) -> Result<(), BlockError> {
        unsafe {
            // The port must be idle (no BSY/DRQ) before a new command.
            if !wait_until(CMD_TIMEOUT_MS, || self.rd(P_TFD) & (TFD_BSY | TFD_DRQ) == 0) {
                return Err(BlockError::Timeout);
            }
            let prdtl = (bytes + 4095) / 4096;
            // Command header 0: CFL = 5 dwords, W, PRDTL.
            let hdr = self.clb_virt;
            let mut dw0 = 5u32 | ((prdtl as u32) << 16);
            if write {
                dw0 |= 1 << 6;
            }
            w32(hdr, dw0);
            w32(hdr + 4, 0); // PRDBC
            w32(hdr + 8, self.ct_phys as u32);
            w32(hdr + 12, (self.ct_phys >> 32) as u32);

            // Command table: zero the CFIS area and PRDT entries we use.
            core::ptr::write_bytes(self.ct_virt as *mut u8, 0, 0x80 + 16 * BOUNCE_PAGES);
            let fis = self.ct_virt as *mut u8;
            let f = |i: usize, v: u8| crate::drivers::mmio::write(fis.add(i), v);
            f(0, 0x27); // H2D register FIS
            f(1, 0x80); // C = command
            f(2, cmd);
            f(4, lba as u8);
            f(5, (lba >> 8) as u8);
            f(6, (lba >> 16) as u8);
            f(7, 0x40); // LBA mode
            f(8, (lba >> 24) as u8);
            f(9, (lba >> 32) as u8);
            f(10, (lba >> 40) as u8);
            f(12, sectors as u8);
            f(13, (sectors >> 8) as u8);

            let mut left = bytes;
            for i in 0..prdtl {
                let e = self.ct_virt + 0x80 + (i as u64) * 16;
                let addr = self.buf_phys + (i as u64) * 4096;
                let len = left.min(4096);
                w32(e, addr as u32);
                w32(e + 4, (addr >> 32) as u32);
                w32(e + 8, 0);
                w32(e + 12, (len as u32 - 1) & 0x3F_FFFF);
                left -= len;
            }

            core::sync::atomic::fence(core::sync::atomic::Ordering::SeqCst);
            self.wr(P_IS, 0xFFFF_FFFF); // clear stale status
            self.wr(P_CI, 1);

            let mut failed = false;
            let done = wait_until(CMD_TIMEOUT_MS, || {
                if self.rd(P_IS) & IS_TFES != 0 {
                    failed = true;
                    return true;
                }
                self.rd(P_CI) & 1 == 0
            });
            core::sync::atomic::fence(core::sync::atomic::Ordering::SeqCst);
            if !done {
                self.recover();
                return Err(BlockError::Timeout);
            }
            if failed || self.rd(P_TFD) & TFD_ERR != 0 {
                self.recover();
                return Err(BlockError::Io);
            }
        }
        Ok(())
    }

    /// Error recovery (AHCI §6.2.2.2, simplified): restart the command engine
    /// and clear the error state so the next command can run.
    fn recover(&mut self) {
        unsafe {
            let cmd = self.rd(P_CMD);
            self.wr(P_CMD, cmd & !CMD_ST);
            wait_until(500, || self.rd(P_CMD) & CMD_CR == 0);
            self.wr(P_SERR, 0xFFFF_FFFF);
            self.wr(P_IS, 0xFFFF_FFFF);
            self.wr(P_CMD, self.rd(P_CMD) | CMD_ST);
        }
    }
}

pub struct AhciDisk {
    name: String,
    model: String,
    sectors: u64,
    port: Mutex<Port>,
}

impl BlockDevice for AhciDisk {
    fn name(&self) -> &str {
        &self.name
    }
    fn model(&self) -> &str {
        &self.model
    }
    fn sector_count(&self) -> u64 {
        self.sectors
    }
    fn read_sectors(&self, lba: u64, count: usize, buf: &mut [u8]) -> Result<(), BlockError> {
        check_io(self.sectors, lba, count, buf.len())?;
        let mut p = self.port.lock();
        let mut done = 0;
        while done < count {
            let n = (count - done).min(p.max_sectors);
            let bytes = n * SECTOR_SIZE;
            p.exec(ATA_READ_DMA_EXT, lba + done as u64, n as u16, bytes, false)?;
            unsafe {
                core::ptr::copy_nonoverlapping(p.buf_virt as *const u8, buf[done * SECTOR_SIZE..].as_mut_ptr(), bytes);
            }
            done += n;
        }
        Ok(())
    }
    fn write_sectors(&self, lba: u64, count: usize, buf: &[u8]) -> Result<(), BlockError> {
        check_io(self.sectors, lba, count, buf.len())?;
        let mut p = self.port.lock();
        let mut done = 0;
        while done < count {
            let n = (count - done).min(p.max_sectors);
            let bytes = n * SECTOR_SIZE;
            unsafe {
                core::ptr::copy_nonoverlapping(buf[done * SECTOR_SIZE..].as_ptr(), p.buf_virt as *mut u8, bytes);
            }
            p.exec(ATA_WRITE_DMA_EXT, lba + done as u64, n as u16, bytes, true)?;
            done += n;
        }
        Ok(())
    }
    fn flush(&self) -> Result<(), BlockError> {
        self.port.lock().exec(ATA_FLUSH_EXT, 0, 0, 0, false)
    }
}

static NEXT_INDEX: Mutex<usize> = Mutex::new(0);

/// Bring up one port; returns the registered disk on success.
unsafe fn init_port(abar: u64, n: u32, dma32: bool) -> Option<AhciDisk> {
    let regs = abar + 0x100 + (n as u64) * 0x80;
    let rd = |off: u64| r32(regs + off);
    let wr = |off: u64, v: u32| w32(regs + off, v);

    // Stop the engine (ST, then FRE) before reprogramming CLB/FB.
    wr(P_CMD, rd(P_CMD) & !CMD_ST);
    if !wait_until(500, || rd(P_CMD) & CMD_CR == 0) {
        return None;
    }
    wr(P_CMD, rd(P_CMD) & !CMD_FRE);
    if !wait_until(500, || rd(P_CMD) & CMD_FR == 0) {
        return None;
    }

    // Page 0: command list at 0 (1 KiB), received FIS at 0x400 (256 B).
    let (clb_phys, clb_virt) = blockdev::dma_alloc(1, dma32)?;
    let (ct_phys, ct_virt) = blockdev::dma_alloc(1, dma32)?;
    // A contiguous run can fail on a fragmented allocator: fall back to fewer pages.
    let (buf_phys, buf_virt, buf_pages) = [BOUNCE_PAGES, 4, 1]
        .iter()
        .find_map(|&p| blockdev::dma_alloc(p, dma32).map(|(ph, v)| (ph, v, p)))?;
    wr(P_CLB, clb_phys as u32);
    wr(P_CLB + 4, (clb_phys >> 32) as u32);
    wr(P_FB, (clb_phys + 0x400) as u32);
    wr(P_FB + 4, ((clb_phys + 0x400) >> 32) as u32);
    wr(P_SERR, 0xFFFF_FFFF);
    wr(P_IE, 0); // polled
    wr(P_IS, 0xFFFF_FFFF);
    wr(P_CMD, rd(P_CMD) | CMD_FRE | CMD_SUD | CMD_POD);

    // Device presence; one COMRESET if the link is not up yet.
    let link_up = || rd(P_SSTS) & 0xF == 3;
    if !wait_until(20, link_up) {
        wr(P_SCTL, (rd(P_SCTL) & !0xF) | 1);
        delay_us(1500);
        wr(P_SCTL, rd(P_SCTL) & !0xF);
        if !wait_until(100, link_up) {
            return None; // empty port
        }
        wr(P_SERR, 0xFFFF_FFFF);
    }
    // Wait for the device's initial D2H FIS (BSY/DRQ clear).
    if !wait_until(1000, || rd(P_TFD) & (TFD_BSY | TFD_DRQ) == 0) {
        crate::serial_println!("[ahci] port {}: device stays busy", n);
        return None;
    }
    let sig = rd(P_SIG);
    if sig != SIG_ATA {
        crate::serial_println!("[ahci] port {}: signature {:#010x} (not an ATA disk), skipped", n, sig);
        return None;
    }
    wr(P_CMD, rd(P_CMD) | CMD_ST);

    let mut port = Port { regs, clb_virt, ct_virt, ct_phys, buf_virt, buf_phys, max_sectors: buf_pages * 4096 / SECTOR_SIZE };
    if port.exec(ATA_IDENTIFY, 0, 0, SECTOR_SIZE, false).is_err() {
        crate::serial_println!("[ahci] port {}: IDENTIFY failed", n);
        return None;
    }
    let id = core::slice::from_raw_parts(buf_virt as *const u16, 256);
    let lba28 = (id[60] as u64) | ((id[61] as u64) << 16);
    let lba48 = if id[83] & (1 << 10) != 0 {
        (id[100] as u64) | ((id[101] as u64) << 16) | ((id[102] as u64) << 32) | ((id[103] as u64) << 48)
    } else {
        0
    };
    let sectors = lba48.max(lba28);
    let model = ata_string(&id[27..47]);
    let serial = ata_string(&id[10..20]);
    // Logical sector size other than 512 (word 106 bit 12) is not supported.
    if id[106] & 0xC000 == 0x4000 && id[106] & (1 << 12) != 0 {
        crate::serial_println!("[ahci] port {}: non-512-byte logical sectors, skipped", n);
        return None;
    }
    if sectors == 0 {
        return None;
    }
    let mut idx = NEXT_INDEX.lock();
    let name = format!("sata{}", *idx);
    *idx += 1;
    Some(AhciDisk {
        name,
        model: if serial.is_empty() { format!("SATA {}", model) } else { format!("SATA {} (s/n {})", model, serial) },
        sectors,
        port: Mutex::new(port),
    })
}

/// Probe every AHCI controller and register its disks.
pub fn init() {
    for d in pci::find_all_class(0x01, 0x06, Some(0x01)) {
        let bar = d.bars[5];
        if !bar.is_mmio() || bar.base == 0 {
            crate::serial_println!("[ahci] {:02x}:{:02x}.{}: no ABAR", d.bus, d.dev, d.func);
            continue;
        }
        d.set_command(d.command() | pci::CMD_MEM_SPACE | pci::CMD_BUS_MASTER | pci::CMD_INTX_DISABLE);
        let abar = match blockdev::map_mmio(bar.base, bar.size.clamp(0x1100, 0x10_0000)) {
            Some(v) => v,
            None => continue,
        };
        unsafe {
            w32(abar + GHC, r32(abar + GHC) | GHC_AE);
            w32(abar + GHC, r32(abar + GHC) | GHC_HR);
            if !wait_until(1000, || r32(abar + GHC) & GHC_HR == 0) {
                crate::serial_println!("[ahci] HBA reset timed out");
                continue;
            }
            w32(abar + GHC, (r32(abar + GHC) | GHC_AE) & !GHC_IE);
            w32(abar + IS, 0xFFFF_FFFF);
            let cap = r32(abar + CAP);
            let pi = r32(abar + PI);
            let dma32 = cap & CAP_S64A == 0;
            crate::serial_println!(
                "[ahci] {:02x}:{:02x}.{} {:04x}:{:04x} ports={:#x} slots={} 64bit={}",
                d.bus, d.dev, d.func, d.vendor, d.device, pi, ((cap >> 8) & 0x1F) + 1, !dma32
            );
            for n in 0..32u32 {
                if pi & (1 << n) == 0 {
                    continue;
                }
                if let Some(disk) = init_port(abar, n, dma32) {
                    crate::serial_println!("[ahci] port {}: {} {} sectors", n, disk.name, disk.sectors);
                    blockdev::register(Arc::new(disk));
                }
            }
        }
    }
}
