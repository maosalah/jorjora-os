//! aarch64 counterpart of `drivers::ata` (mounted at that path by
//! `drivers/mod.rs`). QEMU `virt` has no IDE controller; the system disk is
//! the first whole disk the block layer finds (virtio-blk `vda`, else NVMe /
//! AHCI) that holds MikroFS or no partition table (`blockdev::pick_system_disk`
//! — never the ESP of a UEFI boot), designated through `blockdev::set_system_disk` exactly like the
//! x86 IDE disk is. MikroFS, the journal and fsd already reach the disk only
//! through that handle, so this module just keeps `ata`'s API: sector I/O is
//! forwarded, and the async single-sector read completes synchronously.

use core::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use spin::Mutex;

use crate::drivers::blockdev;

pub const SECTOR_SIZE: usize = 512;
pub const ATA_PRIMARY_IRQ_LINE: usize = 14;
pub const FSD_PARTITION_SECTORS: u64 = 16384;

static PRESENT: AtomicBool = AtomicBool::new(false);
static READS: AtomicU64 = AtomicU64::new(0);
static ASYNC: Mutex<Option<Result<[u8; SECTOR_SIZE], &'static str>>> = Mutex::new(None);

pub fn blk_read_stats() -> (u64, u64) {
    (READS.load(Ordering::Relaxed), 0)
}
pub fn enable_irq() {}
pub fn ack_irq() {}
pub fn irq_count() -> u64 {
    0
}
pub fn reset_count() -> u64 {
    0
}

/// Probe the block layer and adopt its first whole disk as the system disk.
pub fn init() -> bool {
    blockdev::probe();
    if !blockdev::sys_present() {
        // Not simply the first disk: a UEFI boot also has the ESP attached.
        if let Some(d) = blockdev::pick_system_disk() {
            crate::serial_println!("[ata] aarch64: system disk = {} ({} MiB)", d.name(), d.sector_count() / 2048);
            blockdev::set_system_disk(d);
        }
    }
    register_blockdev();
    PRESENT.load(Ordering::SeqCst)
}

/// Called by `blockdev::probe()` (under its lock — must not re-enter the
/// block layer): only records whether a system disk exists.
pub fn register_blockdev() {
    if blockdev::sys_present() {
        PRESENT.store(true, Ordering::SeqCst);
    }
}

pub fn is_present() -> bool {
    PRESENT.load(Ordering::SeqCst)
}

pub fn fsd_partition() -> (u64, u64) {
    let end = blockdev::sys_sector_count().min(2 * FSD_PARTITION_SECTORS);
    (end.saturating_sub(FSD_PARTITION_SECTORS), end)
}

pub fn get_sectors() -> u64 {
    blockdev::sys_sector_count()
}

pub fn read_sector(lba: u64, buffer: &mut [u8; SECTOR_SIZE]) -> Result<(), &'static str> {
    let d = blockdev::system_disk().ok_or("Disk not initialized")?;
    READS.fetch_add(1, Ordering::Relaxed);
    d.read_sectors(lba, 1, buffer).map_err(|_| "Disk read failed")
}

pub fn write_sector(lba: u64, buffer: &[u8; SECTOR_SIZE]) -> Result<(), &'static str> {
    let d = blockdev::system_disk().ok_or("Disk not initialized")?;
    d.write_sectors(lba, 1, buffer).map_err(|_| "Disk write failed")
}

/// "Interrupt-driven" read: completes polled; `false` = not via an IRQ.
pub fn read_sector_irq(lba: u64, buffer: &mut [u8; SECTOR_SIZE]) -> Result<bool, &'static str> {
    read_sector(lba, buffer).map(|_| false)
}

pub fn async_submit(lba: u64) -> Result<(), &'static str> {
    let mut slot = ASYNC.lock();
    if slot.is_some() {
        return Err("async read already outstanding");
    }
    let mut buf = [0u8; SECTOR_SIZE];
    *slot = Some(read_sector(lba, &mut buf).map(|_| buf));
    Ok(())
}

pub fn async_reap(buffer: &mut [u8; SECTOR_SIZE]) -> Result<Option<bool>, &'static str> {
    match ASYNC.lock().take() {
        Some(r) => {
            *buffer = r?;
            Ok(Some(false))
        }
        None => Err("no async read outstanding"),
    }
}

pub fn async_abort() {
    ASYNC.lock().take();
}

pub fn quiesce_for_poweroff() -> bool {
    blockdev::system_disk().map_or(true, |d| d.flush().is_ok())
}
