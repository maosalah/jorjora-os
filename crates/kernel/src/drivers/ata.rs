//! ATA/IDE Disk Driver for MikroOS
//! 
//! Simple PIO mode ATA driver for reading/writing disk sectors

// ATA port/status/command definitions are kept for completeness even when not
// all of them are referenced yet.
#![allow(dead_code)]

use x86_64::instructions::port::Port;
use alloc::vec::Vec;

/// ATA ports for primary bus
const ATA_PRIMARY_DATA: u16 = 0x1F0;
const ATA_PRIMARY_ERROR: u16 = 0x1F1;
const ATA_PRIMARY_SECCOUNT: u16 = 0x1F2;
const ATA_PRIMARY_LBA_LO: u16 = 0x1F3;
const ATA_PRIMARY_LBA_MID: u16 = 0x1F4;
const ATA_PRIMARY_LBA_HI: u16 = 0x1F5;
const ATA_PRIMARY_DRIVE: u16 = 0x1F6;
const ATA_PRIMARY_STATUS: u16 = 0x1F7;
const ATA_PRIMARY_CMD: u16 = 0x1F7;
/// Device Control register (primary): bit1 nIEN disables IRQs, bit2 SRST resets.
const ATA_PRIMARY_CTRL: u16 = 0x3F6;

// ── Interrupt-driven completion signaling (R6-P9) ─────────────────────────────
// The PIO transfer path stays polled (it runs in kernel/boot context that can't
// block), but ATA command-completion interrupts are now enabled and wired: the
// drive raises IRQ 14 on completion, the handler acks it and bumps a counter, and
// it raises an irq_msg line so a future user-space block driver can block on disk
// completion (the disk analog of the NIC RX IRQ). Lock-free: the handler only does
// raw port reads + atomics, never touching the AtaDisk lock (deadlock-free rule).
use core::sync::atomic::AtomicU64;
static ATA_IRQ_COUNT: AtomicU64 = AtomicU64::new(0);
/// Block reads served through the interrupt-driven path, and how many of those the
/// completion IRQ (vs the polled fallback) actually drove.
static BLK_READS_TOTAL: AtomicU64 = AtomicU64::new(0);
static BLK_READS_VIA_IRQ: AtomicU64 = AtomicU64::new(0);
/// irq_msg line used for ATA primary completion (IRQ 14).
pub const ATA_PRIMARY_IRQ_LINE: usize = 14;

/// (interrupt-driven reads, of which IRQ-completed) — heartbeat diagnostics.
pub fn blk_read_stats() -> (u64, u64) {
    (BLK_READS_TOTAL.load(Ordering::Relaxed), BLK_READS_VIA_IRQ.load(Ordering::Relaxed))
}

/// Enable ATA primary completion interrupts: clear nIEN in the device control reg
/// (writing 0 also leaves SRST clear). Any latched status is cleared by reading it.
pub fn enable_irq() {
    unsafe {
        Port::<u8>::new(ATA_PRIMARY_CTRL).write(0x00); // nIEN=0 → IRQs enabled
        let _ = Port::<u8>::new(ATA_PRIMARY_STATUS).read(); // clear any pending
    }
}

/// Acknowledge an ATA primary IRQ from interrupt context: read the status register
/// (this deasserts the drive's INTRQ) and count the completion. Lock-free.
pub fn ack_irq() {
    unsafe {
        let _ = Port::<u8>::new(ATA_PRIMARY_STATUS).read();
    }
    ATA_IRQ_COUNT.fetch_add(1, Ordering::Relaxed);
}

/// Number of ATA primary completion interrupts seen (diagnostics / heartbeat).
pub fn irq_count() -> u64 {
    ATA_IRQ_COUNT.load(Ordering::Relaxed)
}

/// ATA commands
const ATA_CMD_READ_SECTORS: u8 = 0x20;
const ATA_CMD_WRITE_SECTORS: u8 = 0x30;
const ATA_CMD_IDENTIFY: u8 = 0xEC;
const ATA_CMD_FLUSH: u8 = 0xE7;
/// LBA48 ("EXT") variants, used for any LBA beyond the LBA28 range.
const ATA_CMD_READ_SECTORS_EXT: u8 = 0x24;
const ATA_CMD_WRITE_SECTORS_EXT: u8 = 0x34;
const ATA_CMD_FLUSH_EXT: u8 = 0xEA;

/// ATA status bits
const ATA_SR_BSY: u8 = 0x80;  // Busy
const ATA_SR_DRDY: u8 = 0x40; // Drive ready
const ATA_SR_DRQ: u8 = 0x08;  // Data request
const ATA_SR_ERR: u8 = 0x01;  // Error
const ATA_SR_DF: u8 = 0x20;   // Device fault
/// Highest sector count reachable with LBA28 commands (LBA 0x0FFFFFFF is
/// reserved on some drives, so anything at or above it uses LBA48).
const LBA28_MAX_SECTORS: u64 = (1 << 28) - 1;
/// Retries (each preceded by a soft reset) after a failed/timed-out command.
const MAX_RETRIES: u32 = 2;
/// Soft resets performed (diagnostics).
static ATA_RESETS: AtomicU64 = AtomicU64::new(0);

/// Number of SRST recoveries performed so far (diagnostics).
pub fn reset_count() -> u64 {
    ATA_RESETS.load(Ordering::Relaxed)
}
/// Capacity assumed when IDENTIFY fails (the historical test-image size).
const FALLBACK_SECTORS: u64 = 32768;

/// Sector size in bytes
pub const SECTOR_SIZE: usize = 512;

/// ATA disk driver
pub struct AtaDisk {
    data_port: Port<u16>,
    error_port: Port<u8>,
    seccount_port: Port<u8>,
    lba_lo_port: Port<u8>,
    lba_mid_port: Port<u8>,
    lba_hi_port: Port<u8>,
    drive_port: Port<u8>,
    status_port: Port<u8>,
    cmd_port: Port<u8>,
    drive: u8,  // 0 = master, 1 = slave
    pub present: bool,
    pub sectors: u64,
    /// Device supports the 48-bit command set (IDENTIFY word 83 bit 10).
    pub lba48: bool,
}

impl AtaDisk {
    pub const fn new(drive: u8) -> Self {
        AtaDisk {
            data_port: Port::new(ATA_PRIMARY_DATA),
            error_port: Port::new(ATA_PRIMARY_ERROR),
            seccount_port: Port::new(ATA_PRIMARY_SECCOUNT),
            lba_lo_port: Port::new(ATA_PRIMARY_LBA_LO),
            lba_mid_port: Port::new(ATA_PRIMARY_LBA_MID),
            lba_hi_port: Port::new(ATA_PRIMARY_LBA_HI),
            drive_port: Port::new(ATA_PRIMARY_DRIVE),
            status_port: Port::new(ATA_PRIMARY_STATUS),
            cmd_port: Port::new(ATA_PRIMARY_CMD),
            drive,
            present: false,
            sectors: 0,
            lba48: false,
        }
    }

    /// Detect the disk and read its real capacity with IDENTIFY DEVICE. A
    /// hard-coded size silently truncated larger images (the 64 MiB hdd.img
    /// was treated as 16 MiB). If IDENTIFY fails on a drive that otherwise
    /// responds, fall back to the historical 16 MiB so boot still works.
    pub fn init(&mut self) -> bool {
        unsafe {
            // First check if controller responds
            let initial_status = self.status_port.read();
            if initial_status == 0xFF {
                return false; // No controller
            }

            // Select our drive
            self.drive_port.write(0xA0 | (self.drive << 4));

            // Small delay
            for _ in 0..20 {
                let _ = self.status_port.read();
            }

            self.sectors = match self.identify() {
                Some(n) => n,
                None => {
                    crate::serial_println!("[ata] IDENTIFY failed; assuming {} sectors", FALLBACK_SECTORS);
                    FALLBACK_SECTORS
                }
            };
            crate::serial_println!(
                "[ata] drive {}: {} sectors ({} MiB)",
                self.drive, self.sectors, self.sectors * SECTOR_SIZE as u64 / (1024 * 1024)
            );
            self.present = true;

            true
        }
    }

    /// IDENTIFY DEVICE → addressable sector count (the full LBA48 capacity
    /// when the drive supports it; LBA28 otherwise). None if absent/ATAPI/error.
    unsafe fn identify(&mut self) -> Option<u64> {
        self.seccount_port.write(0);
        self.lba_lo_port.write(0);
        self.lba_mid_port.write(0);
        self.lba_hi_port.write(0);
        self.cmd_port.write(ATA_CMD_IDENTIFY);
        if self.status_port.read() == 0 {
            return None; // no device on this position
        }
        if !self.wait_not_busy() {
            return None;
        }
        // Non-zero signature bytes mean ATAPI/SATA-bridge, not plain ATA.
        if self.lba_mid_port.read() != 0 || self.lba_hi_port.read() != 0 {
            return None;
        }
        if !self.wait_drq() {
            return None;
        }
        let mut id = [0u16; 256];
        for w in id.iter_mut() {
            *w = self.data_port.read();
        }
        let lba28 = (id[60] as u64) | ((id[61] as u64) << 16);
        let lba48 = if id[83] & (1 << 10) != 0 {
            (id[100] as u64) | ((id[101] as u64) << 16) | ((id[102] as u64) << 32) | ((id[103] as u64) << 48)
        } else {
            0
        };
        self.lba48 = lba48 != 0;
        let n = if self.lba48 { lba48.max(lba28) } else { lba28.min(LBA28_MAX_SECTORS) };
        if n == 0 { None } else { Some(n) }
    }

    /// Program the task file for a one-sector command at `lba` and issue it.
    /// LBAs at or beyond the LBA28 limit use the 48-bit EXT command (two-byte
    /// FIFO register writes, high bytes first); everything else stays LBA28.
    unsafe fn issue(&mut self, lba: u64, cmd28: u8, cmd48: u8) -> Result<(), &'static str> {
        if lba >= LBA28_MAX_SECTORS {
            if !self.lba48 {
                return Err("LBA out of range");
            }
            self.drive_port.write(0x40 | (self.drive << 4));
            self.seccount_port.write(0);
            self.lba_lo_port.write((lba >> 24) as u8);
            self.lba_mid_port.write((lba >> 32) as u8);
            self.lba_hi_port.write((lba >> 40) as u8);
            self.seccount_port.write(1);
            self.lba_lo_port.write(lba as u8);
            self.lba_mid_port.write((lba >> 8) as u8);
            self.lba_hi_port.write((lba >> 16) as u8);
            self.cmd_port.write(cmd48);
        } else {
            self.drive_port.write(0xE0 | (self.drive << 4) | ((lba >> 24) as u8 & 0x0F));
            self.seccount_port.write(1);
            self.lba_lo_port.write(lba as u8);
            self.lba_mid_port.write((lba >> 8) as u8);
            self.lba_hi_port.write((lba >> 16) as u8);
            self.cmd_port.write(cmd28);
        }
        Ok(())
    }

    /// ATA soft reset (SRST) of the channel, used to recover a wedged drive
    /// after a timeout or error: pulse SRST in the device-control register,
    /// wait for BSY to clear (up to ~3 s), then reselect our drive. nIEN is
    /// left clear (completion IRQs enabled), matching `enable_irq`.
    fn soft_reset(&mut self) -> bool {
        ATA_RESETS.fetch_add(1, Ordering::Relaxed);
        unsafe {
            let mut ctrl: Port<u8> = Port::new(ATA_PRIMARY_CTRL);
            ctrl.write(0x04); // SRST
            crate::drivers::blockdev::delay_us(10);
            ctrl.write(0x00);
            crate::drivers::blockdev::delay_us(2000);
        }
        let status_port = ATA_PRIMARY_STATUS;
        let ok = crate::drivers::blockdev::wait_until(3000, || unsafe {
            Port::<u8>::new(status_port).read() & ATA_SR_BSY == 0
        });
        unsafe {
            self.drive_port.write(0xA0 | (self.drive << 4));
            for _ in 0..20 {
                let _ = self.status_port.read();
            }
        }
        ok && self.wait_not_busy()
    }

    /// After a command completes: BSY clear and neither ERR nor DF set. A
    /// write/flush that only waited for BSY reported failures as success.
    fn wait_done_ok(&mut self) -> bool {
        if !self.wait_not_busy() {
            return false;
        }
        let st = unsafe { self.status_port.read() };
        st & (ATA_SR_ERR | ATA_SR_DF) == 0
    }

    /// Wait for BSY to clear
    fn wait_not_busy(&mut self) -> bool {
        unsafe {
            for _ in 0..100000 {
                let status = self.status_port.read();
                if status & ATA_SR_BSY == 0 {
                    return true;
                }
            }
            false
        }
    }

    /// Wait for DRQ to set
    fn wait_drq(&mut self) -> bool {
        unsafe {
            for _ in 0..100000 {
                let status = self.status_port.read();
                if status & ATA_SR_ERR != 0 {
                    return false;
                }
                if status & ATA_SR_DRQ != 0 {
                    return true;
                }
            }
            false
        }
    }

    /// Read a sector from disk
    pub fn read_sector(&mut self, lba: u64, buffer: &mut [u8; SECTOR_SIZE]) -> Result<(), &'static str> {
        if !self.present {
            return Err("Disk not present");
        }
        if lba >= self.sectors {
            return Err("LBA out of range");
        }

        unsafe {
            // Wait for drive to be ready
            if !self.wait_not_busy() {
                return Err("Disk busy timeout");
            }

            // Select drive, set LBA (28- or 48-bit) and send the read command
            self.issue(lba, ATA_CMD_READ_SECTORS, ATA_CMD_READ_SECTORS_EXT)?;
            
            // Small delay after command
            for _ in 0..50 {
                let _ = self.status_port.read();
            }
            
            // Wait for data
            if !self.wait_drq() {
                return Err("DRQ timeout");
            }
            
            // Read data (256 words = 512 bytes)
            for i in 0..256 {
                let word = self.data_port.read();
                buffer[i * 2] = word as u8;
                buffer[i * 2 + 1] = (word >> 8) as u8;
            }
        }
        
        Ok(())
    }

    /// Interrupt-driven sector read (R6 async-completion). Issues the READ command,
    /// then waits for the ATA completion IRQ (P9) to signal data-ready instead of
    /// busy-polling the status register. Falls back to `wait_drq` (status poll) if the
    /// IRQ doesn't arrive within the spin budget, so it can never regress vs the polled
    /// path. Returns whether the completion **IRQ** (not the fallback) drove the
    /// transfer. Interrupts must be enabled (the handler bumps `ATA_IRQ_COUNT`); this
    /// never disables them. Must be called under the device lock (caller does).
    pub fn read_sector_irq(&mut self, lba: u64, buffer: &mut [u8; SECTOR_SIZE]) -> Result<bool, &'static str> {
        if !self.present {
            return Err("Disk not present");
        }
        if lba >= self.sectors {
            return Err("LBA out of range");
        }
        let baseline = ATA_IRQ_COUNT.load(Ordering::Relaxed);
        unsafe {
            if !self.wait_not_busy() {
                return Err("Disk busy timeout");
            }
            self.issue(lba, ATA_CMD_READ_SECTORS, ATA_CMD_READ_SECTORS_EXT)?;

            // Wait for completion, breaking as soon as EITHER the completion IRQ fires
            // (the disk analog of a NIC RX event) OR the status register reports data
            // ready — whichever happens first. This is never slower than pure polling
            // (no regression on the boot-critical fsd read path) while still wiring and
            // observing the completion interrupt. A bounded budget guards against a hang.
            let mut spun: u32 = 0;
            loop {
                if ATA_IRQ_COUNT.load(Ordering::Relaxed) != baseline {
                    break; // completion IRQ
                }
                let status = self.status_port.read();
                if status & ATA_SR_ERR != 0 {
                    return Err("read error");
                }
                if status & ATA_SR_DRQ != 0 {
                    break; // data ready (poll won the race)
                }
                spun += 1;
                if spun > 200_000 {
                    break;
                }
                core::hint::spin_loop();
            }
            // Confirm DRQ (and poll as the safety net if neither signalled in budget).
            if !self.wait_drq() {
                return Err("DRQ timeout");
            }
            for i in 0..256 {
                let word = self.data_port.read();
                buffer[i * 2] = word as u8;
                buffer[i * 2 + 1] = (word >> 8) as u8;
            }
            // The completion IRQ may land slightly after DRQ in fast emulation; count it
            // as IRQ-driven if the line advanced at any point during this op.
            let via_irq = ATA_IRQ_COUNT.load(Ordering::Relaxed) != baseline;
            BLK_READS_TOTAL.fetch_add(1, Ordering::Relaxed);
            if via_irq {
                BLK_READS_VIA_IRQ.fetch_add(1, Ordering::Relaxed);
            }
            Ok(via_irq)
        }
    }

    /// Write a sector to disk
    pub fn write_sector(&mut self, lba: u64, buffer: &[u8; SECTOR_SIZE]) -> Result<(), &'static str> {
        if !self.present {
            return Err("Disk not present");
        }
        if lba >= self.sectors {
            return Err("LBA out of range");
        }

        unsafe {
            // Wait for drive to be ready
            if !self.wait_not_busy() {
                return Err("Disk busy timeout");
            }

            // Select drive, set LBA (28- or 48-bit) and send the write command
            self.issue(lba, ATA_CMD_WRITE_SECTORS, ATA_CMD_WRITE_SECTORS_EXT)?;
            
            // Wait for DRQ
            if !self.wait_drq() {
                return Err("DRQ timeout");
            }
            
            // Write data (256 words = 512 bytes)
            for i in 0..256 {
                let word = (buffer[i * 2] as u16) | ((buffer[i * 2 + 1] as u16) << 8);
                self.data_port.write(word);
            }
            
            if !self.wait_done_ok() {
                return Err("Write failed (device error)");
            }
            // Flush cache
            self.cmd_port.write(if self.lba48 { ATA_CMD_FLUSH_EXT } else { ATA_CMD_FLUSH });
            if !self.wait_done_ok() {
                return Err("Flush failed (device error)");
            }
        }
        
        Ok(())
    }

    /// Async submission/completion primitives (R6-P14). The command is *issued* by
    /// `async_issue`; the caller then does other work and later `async_ready`/`async_xfer`
    /// to collect the result once the completion IRQ has fired. Splitting issue from
    /// transfer is what makes the I/O truly asynchronous (the CPU is free in between).

    /// Issue a single-sector READ and return immediately (no wait, no transfer).
    fn async_issue(&mut self, lba: u64) -> Result<(), &'static str> {
        if !self.present { return Err("Disk not present"); }
        if lba >= self.sectors { return Err("LBA out of range"); }
        unsafe {
            if !self.wait_not_busy() { return Err("Disk busy timeout"); }
            self.issue(lba, ATA_CMD_READ_SECTORS, ATA_CMD_READ_SECTORS_EXT)?;
        }
        Ok(())
    }

    /// True if the data for an issued read is ready (DRQ set). Reads status only.
    fn async_ready(&mut self) -> bool {
        unsafe { self.status_port.read() & ATA_SR_DRQ != 0 }
    }

    /// Transfer the ready sector (256 words). Assumes DRQ is set (confirmed via
    /// `async_ready` or the completion IRQ).
    fn async_xfer(&mut self, buffer: &mut [u8; SECTOR_SIZE]) -> Result<(), &'static str> {
        unsafe {
            if !self.wait_drq() { return Err("DRQ timeout"); }
            for i in 0..256 {
                let word = self.data_port.read();
                buffer[i * 2] = word as u8;
                buffer[i * 2 + 1] = (word >> 8) as u8;
            }
        }
        Ok(())
    }

    /// Read multiple sectors
    pub fn read_sectors(&mut self, start_lba: u64, count: usize) -> Result<Vec<u8>, &'static str> {
        let mut data = Vec::with_capacity(count * SECTOR_SIZE);
        let mut buffer = [0u8; SECTOR_SIZE];
        
        for i in 0..count {
            self.read_sector(start_lba + i as u64, &mut buffer)?;
            data.extend_from_slice(&buffer);
        }
        
        Ok(data)
    }

    /// Write multiple sectors
    pub fn write_sectors(&mut self, start_lba: u64, data: &[u8]) -> Result<(), &'static str> {
        let sector_count = (data.len() + SECTOR_SIZE - 1) / SECTOR_SIZE;
        let mut buffer = [0u8; SECTOR_SIZE];
        
        for i in 0..sector_count {
            let start = i * SECTOR_SIZE;
            let end = core::cmp::min(start + SECTOR_SIZE, data.len());
            buffer[..SECTOR_SIZE].fill(0);
            buffer[..end - start].copy_from_slice(&data[start..end]);
            self.write_sector(start_lba + i as u64, &buffer)?;
        }
        
        Ok(())
    }
}

// Use a simple static instead of lazy_static to avoid initialization issues
use core::sync::atomic::{AtomicBool, Ordering};
use spin::Mutex;

/// The disk behind a spin Mutex so concurrent sector I/O from multiple CPUs (the
/// in-kernel FS on one CPU and the Ring-3 `fsd` via SYS_BLK_* on another, R2) is
/// serialized — the ATA channel is one-command-at-a-time and the polled port
/// sequence must not interleave. The ATA IRQ handler only signals EOI (I/O is
/// polled), so it never takes this lock → no deadlock.
static ATA_DISK: Mutex<Option<AtaDisk>> = Mutex::new(None);
static ATA_DISK_INIT: AtomicBool = AtomicBool::new(false);

// ── No legacy IDE disk (q35 / UEFI) ──────────────────────────────────────────
// Machines without the PIIX IDE primary-slave disk (q35, which UEFI Secure
// Boot needs, has an ICH9 AHCI controller instead) use another disk the block
// layer found as the system disk — exactly what `arm64/drivers/ata.rs` does:
// `blockdev::pick_system_disk` (MikroFS disk first, never a partitioned disk
// such as the ESP). Every entry point below then forwards to that disk. The
// BIOS + IDE path is untouched: the fallback is only taken when there is no
// IDE controller at all, or on a UEFI boot whose IDE channel has no slave.
static FALLBACK: AtomicBool = AtomicBool::new(false);
static FALLBACK_ASYNC: Mutex<Option<Result<[u8; SECTOR_SIZE], &'static str>>> = Mutex::new(None);

fn fallback() -> bool {
    FALLBACK.load(Ordering::Acquire)
}

fn init_fallback() -> bool {
    use crate::drivers::blockdev;
    blockdev::probe();
    if !blockdev::sys_present() {
        match blockdev::pick_system_disk() {
            Some(d) => {
                crate::serial_println!(
                    "[ata] no IDE disk: system disk = {} ({}, {} MiB)",
                    d.name(), d.model(), d.sector_count() / 2048
                );
                blockdev::set_system_disk(d);
            }
            None => crate::serial_println!("[ata] no IDE disk and no other usable disk"),
        }
    }
    let ok = blockdev::sys_present();
    FALLBACK.store(ok, Ordering::Release);
    ok
}

fn fallback_read(lba: u64, buffer: &mut [u8; SECTOR_SIZE]) -> Result<(), &'static str> {
    let d = crate::drivers::blockdev::system_disk().ok_or("Disk not initialized")?;
    BLK_READS_TOTAL.fetch_add(1, Ordering::Relaxed);
    d.read_sectors(lba, 1, buffer).map_err(|_| "Disk read failed")
}

fn fallback_write(lba: u64, buffer: &[u8; SECTOR_SIZE]) -> Result<(), &'static str> {
    let d = crate::drivers::blockdev::system_disk().ok_or("Disk not initialized")?;
    d.write_sectors(lba, 1, buffer).map_err(|_| "Disk write failed")
}

/// Initialize ATA disk driver
pub fn init() -> bool {
    // Check if ATA controller exists
    let status = unsafe {
        let mut port: Port<u8> = Port::new(ATA_PRIMARY_STATUS);
        port.read()
    };

    if status == 0xFF {
        // No IDE controller: other controllers may still hold the disk.
        return init_fallback();
    }

    // Initialize the disk structure - use drive 1 (slave = disk.img for persistence)
    let result = {
        let mut guard = ATA_DISK.lock();
        let mut disk = AtaDisk::new(1);
        let result = disk.init();
        if result {
            *guard = Some(disk);
            ATA_DISK_INIT.store(true, Ordering::SeqCst);
        }
        result
    };
    // Bring up the generic block layer now that the IDE disk is known: `ata0`
    // becomes the system disk (MikroFS/journal/fsd I/O goes through it), then
    // AHCI / NVMe / virtio-blk and partition tables are probed.
    register_blockdev();
    crate::drivers::blockdev::probe();
    if !result && crate::kernel::handoff::is_uefi() {
        return init_fallback();
    }
    result
}

/// Check if disk is present
pub fn is_present() -> bool {
    ATA_DISK_INIT.load(Ordering::SeqCst) || fallback()
}

/// Get disk size in sectors
/// The fixed raw-block partition handed to the user-space filesystem server
/// (fsd), as `[start, end)` sectors. fsd historically placed itself at
/// `total - 16384` when the driver reported a hard-coded 16 MiB disk, i.e.
/// sectors 16384..32768; pinning it there keeps existing fsd data valid now
/// that the real (larger) capacity is reported, and lets the kernel confine
/// fsd's raw I/O to it instead of the whole disk (MikroFS + its journal).
pub const FSD_PARTITION_SECTORS: u64 = 16384;
pub fn fsd_partition() -> (u64, u64) {
    let end = crate::drivers::blockdev::sys_sector_count().min(2 * FSD_PARTITION_SECTORS);
    (end.saturating_sub(FSD_PARTITION_SECTORS), end)
}

pub fn get_sectors() -> u64 {
    if fallback() {
        return crate::drivers::blockdev::sys_sector_count();
    }
    ATA_DISK.lock().as_ref().map(|d| d.sectors).unwrap_or(0)
}

// ── Async block I/O submission/completion (R6-P14) ────────────────────────────
// A single outstanding async read (the ATA channel is one-command-at-a-time). While
// ATA_ASYNC_BUSY is set, a READ command was submitted and not yet reaped. A
// synchronous op that finds it in flight must NOT wait for the submitter to reap:
// it may be running in a syscall with interrupts off on the only CPU, so the
// submitter (fsd) can never run again — the boot-time deadlock when the
// compositor's "display" registration wrote the boot counter while fsd's async
// self-test was in flight. Instead it completes the read itself (`take_over_async`),
// parks the sector in ASYNC_STASH, and `async_reap` later hands it over. The
// window is covered under ATA_DISK: submit sets BUSY while holding the lock, sync
// ops check BUSY after taking the lock. A dead submitter is cleared via
// `async_abort` on teardown.
static ATA_ASYNC_BUSY: AtomicBool = AtomicBool::new(false);
static ATA_ASYNC_BASELINE: AtomicU64 = AtomicU64::new(0);
/// The in-flight async read, completed early by a synchronous op (Ok = data).
static ASYNC_STASH: Mutex<Option<Result<[u8; SECTOR_SIZE], &'static str>>> = Mutex::new(None);

/// With the channel lock held: if an async read is in flight and not yet
/// taken over, finish it now (bounded by the DRQ timeout) so the channel is
/// free for the caller's command.
fn take_over_async(disk: &mut AtaDisk) {
    if !ATA_ASYNC_BUSY.load(Ordering::Acquire) {
        return;
    }
    let mut stash = ASYNC_STASH.lock();
    if stash.is_some() {
        return; // already completed; waiting for the submitter to reap it
    }
    let mut buf = [0u8; SECTOR_SIZE];
    *stash = Some(disk.async_xfer(&mut buf).map(|_| buf));
}

/// Submit a single-sector async READ (R6-P14): issue the command and return
/// immediately. The caller does other work, then `async_reap`s the data once the
/// completion IRQ has fired. Returns EBUSY if a read is already outstanding.
pub fn async_submit(lba: u64) -> Result<(), &'static str> {
    if fallback() {
        // Completes synchronously; reaped by the next `async_reap`.
        let mut slot = FALLBACK_ASYNC.lock();
        if slot.is_some() {
            return Err("async read already outstanding");
        }
        let mut buf = [0u8; SECTOR_SIZE];
        *slot = Some(fallback_read(lba, &mut buf).map(|_| buf));
        return Ok(());
    }
    let mut g = ATA_DISK.lock();
    if ATA_ASYNC_BUSY.load(Ordering::Acquire) {
        return Err("async read already outstanding");
    }
    let disk = g.as_mut().ok_or("Disk not initialized")?;
    disk.async_issue(lba)?;
    ATA_ASYNC_BASELINE.store(ATA_IRQ_COUNT.load(Ordering::Relaxed), Ordering::Relaxed);
    ATA_ASYNC_BUSY.store(true, Ordering::Release); // command now in flight
    Ok(())
}

/// Try to complete the outstanding async read (R6-P14). Returns Ok(Some(via_irq)) and
/// fills `buffer` once the data is ready (via_irq = the completion IRQ, not a poll,
/// signalled it); Ok(None) if still pending; Err on misuse.
pub fn async_reap(buffer: &mut [u8; SECTOR_SIZE]) -> Result<Option<bool>, &'static str> {
    if fallback() {
        return match FALLBACK_ASYNC.lock().take() {
            Some(r) => {
                *buffer = r?;
                Ok(Some(false))
            }
            None => Err("no async read outstanding"),
        };
    }
    let mut g = ATA_DISK.lock();
    if !ATA_ASYNC_BUSY.load(Ordering::Acquire) {
        return Err("no async read outstanding");
    }
    // A synchronous op already completed it (see `take_over_async`).
    if let Some(done) = ASYNC_STASH.lock().take() {
        ATA_ASYNC_BUSY.store(false, Ordering::Release);
        let via_irq = ATA_IRQ_COUNT.load(Ordering::Relaxed) != ATA_ASYNC_BASELINE.load(Ordering::Relaxed);
        *buffer = done?;
        return Ok(Some(via_irq));
    }
    let disk = g.as_mut().ok_or("Disk not initialized")?;
    let baseline = ATA_ASYNC_BASELINE.load(Ordering::Relaxed);
    let via_irq = ATA_IRQ_COUNT.load(Ordering::Relaxed) != baseline;
    if !via_irq && !disk.async_ready() {
        return Ok(None); // disk still working — caller is free to do other things
    }
    disk.async_xfer(buffer)?;
    ATA_ASYNC_BUSY.store(false, Ordering::Release);
    Ok(Some(via_irq))
}

/// Abort any outstanding async read (called when the submitting process dies, so a
/// crashed submitter can't wedge the device for everyone else).
pub fn async_abort() {
    if fallback() {
        FALLBACK_ASYNC.lock().take();
        return;
    }
    if ATA_ASYNC_BUSY.swap(false, Ordering::AcqRel) {
        if ASYNC_STASH.lock().take().is_some() {
            return; // already drained by a synchronous op
        }
        // Drain any latched data so the channel is clean for the next command.
        if let Some(disk) = ATA_DISK.lock().as_mut() {
            let mut scratch = [0u8; SECTOR_SIZE];
            let _ = disk.async_xfer(&mut scratch);
        }
    }
}

/// Run one disk command under the channel lock, recovering from a failed or
/// timed-out command with a soft reset (SRST) and retrying up to
/// `MAX_RETRIES` times. Argument errors (LBA out of range, no disk) are not
/// retried. An in-flight async read is completed first (`take_over_async`).
fn with_disk<T>(mut op: impl FnMut(&mut AtaDisk) -> Result<T, &'static str>) -> Result<T, &'static str> {
    {
        let mut g = ATA_DISK.lock();
        let disk = match g.as_mut() {
            Some(d) => d,
            None => return Err("Disk not initialized"),
        };
        take_over_async(disk);
        let mut attempt = 0;
        loop {
            match op(disk) {
                Ok(v) => {
                    if attempt > 0 {
                        crate::serial_println!("[ata] recovered after {} SRST retr(ies)", attempt);
                    }
                    return Ok(v);
                }
                Err(e) if e == "LBA out of range" || e == "Disk not present" => return Err(e),
                Err(e) => {
                    if attempt >= MAX_RETRIES {
                        crate::serial_println!("[ata] I/O failed after {} retries: {}", attempt, e);
                        return Err(e);
                    }
                    attempt += 1;
                    crate::serial_println!("[ata] {} -> soft reset + retry {}/{}", e, attempt, MAX_RETRIES);
                    if !disk.soft_reset() {
                        crate::serial_println!("[ata] soft reset: drive still busy");
                    }
                }
            }
        }
    }
}

/// Read sector wrapper (SRST + retry on failure).
pub fn read_sector(lba: u64, buffer: &mut [u8; SECTOR_SIZE]) -> Result<(), &'static str> {
    if fallback() {
        return fallback_read(lba, buffer);
    }
    with_disk(|d| d.read_sector(lba, buffer))
}

/// Write sector wrapper (SRST + retry on failure).
pub fn write_sector(lba: u64, buffer: &[u8; SECTOR_SIZE]) -> Result<(), &'static str> {
    if fallback() {
        return fallback_write(lba, buffer);
    }
    with_disk(|d| d.write_sector(lba, buffer))
}

/// Power-off/reboot barrier (`kernel::power`): take the channel lock, let the
/// device finish whatever it is doing, issue FLUSH CACHE, then keep the lock
/// held forever (the guard is leaked) so no CPU — the in-kernel FS or the
/// Ring-3 fsd via SYS_BLK_* — can start another write before the machine goes
/// down. Returns false if the flush reported an error. Never call this on a
/// path that expects to keep using the disk.
pub fn quiesce_for_poweroff() -> bool {
    if fallback() {
        return crate::drivers::blockdev::system_disk().map_or(true, |d| d.flush().is_ok());
    }
    let mut g = ATA_DISK.lock();
    let ok = match g.as_mut() {
        Some(disk) => unsafe {
            // An outstanding async READ (fsd) is simply superseded by the flush.
            let _ = disk.wait_not_busy();
            disk.drive_port.write(0xE0 | (disk.drive << 4));
            disk.cmd_port.write(if disk.lba48 { ATA_CMD_FLUSH_EXT } else { ATA_CMD_FLUSH });
            disk.wait_done_ok()
        },
        None => true,
    };
    core::mem::forget(g);
    ok
}

/// Interrupt-driven sector read wrapper (R6). Returns whether the completion IRQ
/// (not the polled fallback) drove the transfer. SRST + retry on failure.
pub fn read_sector_irq(lba: u64, buffer: &mut [u8; SECTOR_SIZE]) -> Result<bool, &'static str> {
    if fallback() {
        return fallback_read(lba, buffer).map(|_| false);
    }
    with_disk(|d| d.read_sector_irq(lba, buffer))
}

// ── BlockDevice adapter ──────────────────────────────────────────────────────
// Exposes the legacy IDE PIO disk (the MikroFS/fsd disk, primary slave) through
// the generic `drivers::blockdev` layer as `ata0`. All I/O goes through the
// locked wrappers above, so it serializes with MikroFS, the journal and fsd.

struct AtaBlockDevice {
    sectors: u64,
}

impl crate::drivers::blockdev::BlockDevice for AtaBlockDevice {
    fn name(&self) -> &str {
        "ata0"
    }
    fn model(&self) -> &str {
        "IDE PIO disk (primary slave, MikroFS)"
    }
    fn sector_count(&self) -> u64 {
        self.sectors
    }
    fn read_sectors(&self, lba: u64, count: usize, buf: &mut [u8]) -> Result<(), crate::drivers::blockdev::BlockError> {
        use crate::drivers::blockdev::{check_io, BlockError};
        check_io(self.sectors, lba, count, buf.len())?;
        let mut sec = [0u8; SECTOR_SIZE];
        for i in 0..count {
            // With interrupts on, the R6 interrupt-driven read (it has its own
            // polled fallback); during early boot the plain polled read.
            let r = if x86_64::instructions::interrupts::are_enabled() {
                read_sector_irq(lba + i as u64, &mut sec).map(|_| ())
            } else {
                read_sector(lba + i as u64, &mut sec)
            };
            r.map_err(|_| BlockError::Io)?;
            buf[i * SECTOR_SIZE..(i + 1) * SECTOR_SIZE].copy_from_slice(&sec);
        }
        Ok(())
    }
    fn write_sectors(&self, lba: u64, count: usize, buf: &[u8]) -> Result<(), crate::drivers::blockdev::BlockError> {
        use crate::drivers::blockdev::{check_io, BlockError};
        check_io(self.sectors, lba, count, buf.len())?;
        let mut sec = [0u8; SECTOR_SIZE];
        for i in 0..count {
            sec.copy_from_slice(&buf[i * SECTOR_SIZE..(i + 1) * SECTOR_SIZE]);
            write_sector(lba + i as u64, &sec).map_err(|_| BlockError::Io)?;
        }
        Ok(())
    }
    fn flush(&self) -> Result<(), crate::drivers::blockdev::BlockError> {
        Ok(()) // write_sector already issues FLUSH CACHE after every sector
    }
}

/// Register the IDE disk with the block layer as `ata0` and designate it the
/// system (MikroFS / journal / fsd) disk. No-op if absent; idempotent.
pub fn register_blockdev() {
    if !ATA_DISK_INIT.load(Ordering::SeqCst) || crate::drivers::blockdev::sys_present() {
        return;
    }
    let sectors = get_sectors();
    if sectors > 0 {
        crate::drivers::blockdev::set_system_disk(alloc::sync::Arc::new(AtaBlockDevice { sectors }));
    }
}
