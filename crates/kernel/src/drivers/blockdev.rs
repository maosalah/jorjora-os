//! Generic block-device layer.
//!
//! Every disk driver (legacy ATA PIO, AHCI, NVMe, virtio-blk) exposes its media
//! through the [`BlockDevice`] trait and registers it here. Partition tables
//! (GPT with an MBR fallback, see `gpt.rs`) found on a whole disk are exposed as
//! further `BlockDevice`s (`Partition`) that forward to the parent with an LBA
//! offset and a bounds check, so filesystem drivers (FAT, ...) never see more
//! than their own partition.
//!
//! The registry is probed once, lazily (`probe()`; the first `devices()` /
//! `find()` call does it), so the boot order does not matter: whatever drivers
//! are ready by then are registered. All controllers are driven polled.
//!
//! Sector addressing in the trait is in the device's logical sector size
//! (`sector_size()`); every driver here only accepts 512-byte media, which is
//! what the partition and FAT code assume.

use alloc::string::{String, ToString};
use alloc::sync::Arc;
use alloc::vec::Vec;
use core::sync::atomic::{AtomicBool, Ordering};
use spin::Mutex;
#[cfg(not(target_arch = "aarch64"))]
use x86_64::instructions::port::Port;
use x86_64::structures::paging::{Mapper, Page, PageTableFlags, PhysFrame, Size4KiB};
use x86_64::{PhysAddr, VirtAddr};

use crate::kernel::memory;

pub const SECTOR_SIZE: usize = 512;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BlockError {
    /// LBA/count outside the device.
    OutOfRange,
    /// Device reported an error (status/TFD/completion status).
    Io,
    /// Command did not complete in time.
    Timeout,
    /// Write to a read-only device.
    ReadOnly,
    /// Buffer length does not match `count * sector_size`.
    BadBuffer,
    /// No such device / not initialized.
    NoDevice,
}

impl BlockError {
    pub fn as_str(&self) -> &'static str {
        match self {
            BlockError::OutOfRange => "LBA out of range",
            BlockError::Io => "I/O error",
            BlockError::Timeout => "timeout",
            BlockError::ReadOnly => "read-only device",
            BlockError::BadBuffer => "bad buffer size",
            BlockError::NoDevice => "no such device",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DevKind {
    Disk,
    Partition,
}

/// A random-access sector device. Implementations serialize internally (the
/// controllers are polled and single-command), so `&self` methods are safe to
/// call from any CPU.
pub trait BlockDevice: Send + Sync {
    /// Short registry name, e.g. `sata0`, `nvme0n1`, `vda`, `sata0p1`.
    fn name(&self) -> &str;
    /// Human-readable model / description.
    fn model(&self) -> &str;
    /// Logical sector size in bytes (always 512 for the drivers here).
    fn sector_size(&self) -> u32 {
        SECTOR_SIZE as u32
    }
    /// Number of addressable sectors.
    fn sector_count(&self) -> u64;
    /// Read `count` sectors at `lba` into `buf` (`buf.len() == count * sector_size`).
    fn read_sectors(&self, lba: u64, count: usize, buf: &mut [u8]) -> Result<(), BlockError>;
    /// Write `count` sectors at `lba` from `buf`.
    fn write_sectors(&self, lba: u64, count: usize, buf: &[u8]) -> Result<(), BlockError>;
    /// Flush the device's volatile write cache.
    fn flush(&self) -> Result<(), BlockError>;
    fn kind(&self) -> DevKind {
        DevKind::Disk
    }
    fn read_only(&self) -> bool {
        false
    }
    /// Partition-only: (parent name, first LBA on the parent, type description).
    fn partition_info(&self) -> Option<(String, u64, String)> {
        None
    }
}

/// Common argument check for driver implementations.
pub fn check_io(dev_sectors: u64, lba: u64, count: usize, buf_len: usize) -> Result<(), BlockError> {
    if buf_len != count * SECTOR_SIZE {
        return Err(BlockError::BadBuffer);
    }
    let end = lba.checked_add(count as u64).ok_or(BlockError::OutOfRange)?;
    if end > dev_sectors {
        return Err(BlockError::OutOfRange);
    }
    Ok(())
}

// ── Partition wrapper ───────────────────────────────────────────────────────

pub struct Partition {
    name: String,
    model: String,
    parent: Arc<dyn BlockDevice>,
    start: u64,
    count: u64,
    type_desc: String,
}

impl Partition {
    pub fn new(name: String, parent: Arc<dyn BlockDevice>, start: u64, count: u64, type_desc: String, label: String) -> Partition {
        let model = if label.is_empty() { type_desc.clone() } else { alloc::format!("{} \"{}\"", type_desc, label) };
        Partition { name, model, parent, start, count, type_desc }
    }
}

impl BlockDevice for Partition {
    fn name(&self) -> &str {
        &self.name
    }
    fn model(&self) -> &str {
        &self.model
    }
    fn sector_count(&self) -> u64 {
        self.count
    }
    fn read_sectors(&self, lba: u64, count: usize, buf: &mut [u8]) -> Result<(), BlockError> {
        check_io(self.count, lba, count, buf.len())?;
        self.parent.read_sectors(self.start + lba, count, buf)
    }
    fn write_sectors(&self, lba: u64, count: usize, buf: &[u8]) -> Result<(), BlockError> {
        check_io(self.count, lba, count, buf.len())?;
        self.parent.write_sectors(self.start + lba, count, buf)
    }
    fn flush(&self) -> Result<(), BlockError> {
        self.parent.flush()
    }
    fn kind(&self) -> DevKind {
        DevKind::Partition
    }
    fn read_only(&self) -> bool {
        self.parent.read_only()
    }
    fn partition_info(&self) -> Option<(String, u64, String)> {
        Some((String::from(self.parent.name()), self.start, self.type_desc.clone()))
    }
}

// ── Registry ────────────────────────────────────────────────────────────────

static REGISTRY: Mutex<Vec<Arc<dyn BlockDevice>>> = Mutex::new(Vec::new());
static PROBED: AtomicBool = AtomicBool::new(false);
static PROBING: Mutex<()> = Mutex::new(());

/// Register a device (name must be unique; a duplicate is ignored).
pub fn register(dev: Arc<dyn BlockDevice>) {
    let mut r = REGISTRY.lock();
    if r.iter().any(|d| d.name() == dev.name()) {
        return;
    }
    crate::serial_println!(
        "[blk] {} : {} sectors ({} MiB) {}",
        dev.name(),
        dev.sector_count(),
        dev.sector_count() * dev.sector_size() as u64 / (1024 * 1024),
        dev.model()
    );
    r.push(dev);
}

/// Probe every storage controller once and scan the partition tables of every
/// whole disk found. Idempotent; concurrent callers wait for the first.
pub fn probe() {
    if PROBED.load(Ordering::Acquire) {
        return;
    }
    let _g = PROBING.lock();
    if PROBED.load(Ordering::Acquire) {
        return;
    }
    crate::serial_println!("[blk] probing storage controllers...");
    crate::drivers::ata::register_blockdev(); // idempotent (ata::init already did it)
    crate::drivers::ahci::init();
    crate::drivers::nvme::init();
    crate::drivers::virtio_blk::init();

    let disks: Vec<Arc<dyn BlockDevice>> = REGISTRY.lock().iter().filter(|d| d.kind() == DevKind::Disk).cloned().collect();
    for d in disks {
        for p in crate::drivers::gpt::scan(&d) {
            register(Arc::new(p));
        }
    }
    PROBED.store(true, Ordering::Release);
    self_test();
}

// ── System disk (MikroFS + journal + fsd partition) ─────────────────────────
//
// The persistence disk (today the IDE PIO `ata0`) is reached by MikroFS, its
// write-ahead journal and the fsd raw-block syscalls ONLY through this handle,
// never through `drivers::ata` directly, so the disk can be backed by any
// `BlockDevice` (AHCI/NVMe/virtio) without touching the filesystem code. It
// is set by the driver that owns the disk when it registers (and is
// independent of `probe()`, so early boot ordering cannot leave it unset).

static SYSTEM_DISK: Mutex<Option<Arc<dyn BlockDevice>>> = Mutex::new(None);

/// Designate `dev` as the system (persistence) disk. Registers it too.
pub fn set_system_disk(dev: Arc<dyn BlockDevice>) {
    register(dev.clone());
    *SYSTEM_DISK.lock() = Some(dev);
}

/// The system disk, if one was designated.
pub fn system_disk() -> Option<Arc<dyn BlockDevice>> {
    SYSTEM_DISK.lock().clone()
}

/// Sectors on the system disk (0 if none).
pub fn sys_sector_count() -> u64 {
    system_disk().map_or(0, |d| d.sector_count())
}

/// True if a system disk is available.
pub fn sys_present() -> bool {
    SYSTEM_DISK.lock().is_some()
}

/// Read one 512-byte sector of the system disk (any LBA the device supports;
/// the ATA adapter switches to LBA48 commands above the LBA28 range).
pub fn sys_read_sector(lba: u64, buf: &mut [u8; SECTOR_SIZE]) -> Result<(), &'static str> {
    let d = system_disk().ok_or("no system disk")?;
    d.read_sectors(lba, 1, &mut buf[..]).map_err(|e| e.as_str())
}

/// Write one 512-byte sector of the system disk (durable on return: the
/// device's write cache is flushed by the driver or here).
pub fn sys_write_sector(lba: u64, buf: &[u8; SECTOR_SIZE]) -> Result<(), &'static str> {
    let d = system_disk().ok_or("no system disk")?;
    d.write_sectors(lba, 1, &buf[..]).map_err(|e| e.as_str())
}

/// Read `count` sectors of the system disk into `buf` (`count * 512` bytes).
pub fn sys_read_sectors(lba: u64, count: usize, buf: &mut [u8]) -> Result<(), BlockError> {
    system_disk().ok_or(BlockError::NoDevice)?.read_sectors(lba, count, buf)
}

/// Write `count` sectors of the system disk from `buf` (`count * 512` bytes).
pub fn sys_write_sectors(lba: u64, count: usize, buf: &[u8]) -> Result<(), BlockError> {
    system_disk().ok_or(BlockError::NoDevice)?.write_sectors(lba, count, buf)
}

/// Whether `probe()` has completed.
pub fn is_probed() -> bool {
    PROBED.load(Ordering::Acquire)
}

/// Snapshot of every registered device (disks and partitions).
pub fn devices() -> Vec<Arc<dyn BlockDevice>> {
    probe();
    REGISTRY.lock().clone()
}

/// Look a device up by name (`sata0p1`) or by its `/dev/` path.
pub fn find(name: &str) -> Option<Arc<dyn BlockDevice>> {
    probe();
    let n = name.strip_prefix("/dev/").unwrap_or(name);
    REGISTRY.lock().iter().find(|d| d.name() == n).cloned()
}

/// Drop every registered partition of disk `disk` (after its partition
/// table was rewritten or the whole disk was formatted). Returns the names
/// removed. Callers make sure none of them is mounted.
pub fn remove_partitions_of(disk: &str) -> Vec<String> {
    let mut r = REGISTRY.lock();
    let mut gone = Vec::new();
    r.retain(|d| {
        let child = d.partition_info().map_or(false, |(parent, _, _)| parent == disk);
        if child {
            gone.push(String::from(d.name()));
        }
        !child
    });
    gone
}

/// Re-read the partition table of whole disk `disk`: forget its old
/// partitions and register what the table describes now. Returns the new
/// partition names.
pub fn rescan_disk(disk: &str) -> Vec<String> {
    let Some(d) = find(disk).filter(|d| d.kind() == DevKind::Disk) else { return Vec::new() };
    remove_partitions_of(disk);
    let mut names = Vec::new();
    for p in crate::drivers::gpt::scan(&d) {
        names.push(String::from(p.name()));
        register(Arc::new(p));
    }
    names
}

/// Flush every whole disk (shutdown helper). Returns false if any flush failed.
pub fn flush_all() -> bool {
    let disks: Vec<Arc<dyn BlockDevice>> = REGISTRY.lock().iter().filter(|d| d.kind() == DevKind::Disk).cloned().collect();
    let mut ok = true;
    for d in disks {
        if d.flush().is_err() {
            ok = false;
        }
    }
    ok
}

/// Boot-time check, logged on serial: identify FAT volumes on every partition
/// (and unpartitioned disk) and list their root directory. On a disk whose
/// model/serial carries `MIKROTEST` (the scratch disks made by
/// scripts/mkdisks.sh) also do a write / read-back / restore of its last sector.
fn self_test() {
    let devs = REGISTRY.lock().clone();
    for d in &devs {
        if d.name().starts_with("ata") && d.kind() == DevKind::Disk {
            continue; // the MikroFS disk: never touched here
        }
        if let Some(vol) = crate::servers::fat::FatVolume::open(d.clone()) {
            crate::serial_println!(
                "[fat] {}: FAT{} label=\"{}\" cluster={}B clusters={}",
                d.name(), vol.fat_bits(), vol.label(), vol.cluster_bytes(), vol.cluster_count()
            );
            match vol.read_dir_path("/") {
                Ok(entries) => {
                    for e in entries.iter().take(16) {
                        crate::serial_println!("[fat]   {} {:>9} {}", if e.is_dir { "d" } else { "-" }, e.size, e.name);
                    }
                }
                Err(e) => crate::serial_println!("[fat]   readdir failed: {}", e),
            }
            verify_manifest(d.name(), &vol);
        }
        if d.kind() == DevKind::Disk && d.model().contains("MIKROTEST") && !d.read_only() {
            write_self_test(d.as_ref());
        }
    }
}

/// If the volume carries MANIFEST.TXT (`<size> <crc32-hex> <path>` lines, as
/// written by scripts/mkdisks.py), re-read every listed file through the FAT
/// driver and compare size and CRC32.
fn verify_manifest(dev: &str, vol: &crate::servers::fat::FatVolume) {
    let m = match vol.lookup("/MANIFEST.TXT") {
        Ok(Some(e)) => e,
        _ => return,
    };
    let text = match vol.read_file(&m, 1 << 20) {
        Ok(t) => t,
        Err(e) => {
            crate::serial_println!("[fat] {}: MANIFEST.TXT unreadable: {}", dev, e);
            return;
        }
    };
    let (mut total, mut ok) = (0usize, 0usize);
    for line in core::str::from_utf8(&text).unwrap_or("").lines() {
        let mut it = line.splitn(3, ' ');
        let (Some(sz), Some(crc), Some(path)) = (it.next(), it.next(), it.next()) else { continue };
        total += 1;
        let good = match vol.lookup(path) {
            Ok(Some(e)) => match vol.read_file(&e, 64 << 20) {
                Ok(data) => {
                    data.len().to_string() == sz && alloc::format!("{:08x}", crate::servers::mikrofs::crc32(&data)) == crc
                }
                Err(_) => false,
            },
            _ => false,
        };
        if good {
            ok += 1;
        } else {
            crate::serial_println!("[fat] {}: MISMATCH {}", dev, path);
        }
    }
    crate::serial_println!("[fat] {}: manifest verify {}/{} files OK{}", dev, ok, total, if ok == total { " (PASS)" } else { " (FAIL)" });
}

fn write_self_test(d: &dyn BlockDevice) {
    let n = d.sector_count();
    if n < 4 {
        return;
    }
    let lba = n - 2;
    let mut orig = alloc::vec![0u8; SECTOR_SIZE * 2];
    if d.read_sectors(lba, 2, &mut orig).is_err() {
        crate::serial_println!("[blk] {} write-test: read failed", d.name());
        return;
    }
    let mut pat = alloc::vec![0u8; SECTOR_SIZE * 2];
    for (i, b) in pat.iter_mut().enumerate() {
        *b = (i as u8).wrapping_mul(31).wrapping_add(0x5A);
    }
    let mut back = alloc::vec![0u8; SECTOR_SIZE * 2];
    let ok = d.write_sectors(lba, 2, &pat).is_ok()
        && d.flush().is_ok()
        && d.read_sectors(lba, 2, &mut back).is_ok()
        && back == pat;
    let restored = d.write_sectors(lba, 2, &orig).is_ok() && d.flush().is_ok();
    crate::serial_println!(
        "[blk] {} write-test (LBA {}..{}): {} (restored={})",
        d.name(), lba, lba + 1, if ok { "PASS" } else { "FAIL" }, restored
    );
}

// ── Shared low-level helpers for the PCI storage drivers ───────────────────

/// Busy-wait about `us` microseconds (one port-0x80 write is ~1 µs).
pub(crate) fn delay_us(us: u32) {
    #[cfg(target_arch = "aarch64")]
    crate::arm64::cpu::delay_us(us as u64);
    #[cfg(not(target_arch = "aarch64"))]
    for _ in 0..us {
        unsafe { Port::<u8>::new(0x80).write(0) };
    }
}

/// Poll `cond` for up to `ms` milliseconds (10 µs granularity).
pub(crate) fn wait_until(ms: u32, mut cond: impl FnMut() -> bool) -> bool {
    for _ in 0..ms.saturating_mul(100) {
        if cond() {
            return true;
        }
        delay_us(10);
    }
    cond()
}

/// Map a device's MMIO registers uncached into the physical-memory window
/// (same scheme as `xhci::map_mmio`). Returns the virtual base.
pub(crate) fn map_mmio(phys: u64, bytes: u64) -> Option<u64> {
    let phys_off = memory::get_phys_offset();
    if phys_off == 0 || phys == 0 {
        return None;
    }
    let virt_base = phys_off + phys;
    let pages = ((bytes + 0xFFF) / 0x1000).max(1);
    let flags = PageTableFlags::PRESENT | PageTableFlags::WRITABLE | PageTableFlags::NO_CACHE | PageTableFlags::NO_EXECUTE;
    use x86_64::structures::paging::mapper::MapToError;
    let res = memory::with_runtime_mapper(|mapper, alloc| {
        for i in 0..pages {
            let page = Page::<Size4KiB>::containing_address(VirtAddr::new(virt_base + i * 0x1000));
            let frame = PhysFrame::<Size4KiB>::containing_address(PhysAddr::new(phys + i * 0x1000));
            unsafe {
                match mapper.map_to(page, frame, flags, alloc) {
                    Ok(f) => f.flush(),
                    Err(MapToError::PageAlreadyMapped(existing)) if existing == frame => {}
                    Err(MapToError::ParentEntryHugePage) => {}
                    Err(_) => return Err(memory::MapError::MappingFailed),
                }
            }
        }
        Ok(())
    });
    res.ok().map(|_| virt_base)
}

/// Zeroed physically-contiguous DMA memory `(phys, virt)`; below 4 GiB when
/// `dma32` (controllers without 64-bit addressing).
pub(crate) fn dma_alloc(pages: usize, dma32: bool) -> Option<(u64, u64)> {
    if dma32 {
        memory::alloc_dma32(pages)
    } else {
        memory::alloc_dma(pages)
    }
}

#[inline]
pub(crate) unsafe fn r32(a: u64) -> u32 {
    crate::drivers::mmio::read(a as *const u32)
}
#[inline]
pub(crate) unsafe fn w32(a: u64, v: u32) {
    crate::drivers::mmio::write(a as *mut u32, v)
}
#[inline]
pub(crate) unsafe fn r64(a: u64) -> u64 {
    (r32(a) as u64) | ((r32(a + 4) as u64) << 32)
}
#[inline]
pub(crate) unsafe fn w64(a: u64, v: u64) {
    w32(a, v as u32);
    w32(a + 4, (v >> 32) as u32);
}

/// ATA IDENTIFY strings are big-endian word pairs padded with spaces.
pub(crate) fn ata_string(words: &[u16]) -> String {
    let mut s = String::new();
    for w in words {
        for b in [(w >> 8) as u8, *w as u8] {
            if (0x20..0x7F).contains(&b) {
                s.push(b as char);
            }
        }
    }
    String::from(s.trim())
}

/// Trimmed ASCII from a byte field (NVMe/virtio identify strings).
pub(crate) fn ascii_field(bytes: &[u8]) -> String {
    let s: String = bytes.iter().take_while(|&&b| b != 0).filter(|b| (0x20..0x7F).contains(*b)).map(|&b| b as char).collect();
    String::from(s.trim())
}

// ── System-disk choice without a legacy IDE disk ────────────────────────────

/// Pick the system disk among the probed whole disks when there is no IDE
/// `ata0` (q35/UEFI x86 machines, aarch64 `virt`): a disk that already holds
/// MikroFS (superblock magic at LBA 100) wins; otherwise the first writable
/// disk without a partition table or boot sector (no 0x55AA at LBA 0, no
/// "EFI PART" at LBA 1), so the EFI System Partition the machine booted from
/// is never formatted. Call after [`probe`], outside the probe lock.
pub fn pick_system_disk() -> Option<Arc<dyn BlockDevice>> {
    const MIKROFS_SB_LBA: u64 = 100;
    const MIKROFS_MAGIC: u32 = 0x4D49_4B52;
    let disks: Vec<Arc<dyn BlockDevice>> =
        devices().into_iter().filter(|d| d.kind() == DevKind::Disk && !d.read_only()).collect();
    let mut sec = [0u8; SECTOR_SIZE];
    for d in &disks {
        if d.sector_count() > MIKROFS_SB_LBA
            && d.read_sectors(MIKROFS_SB_LBA, 1, &mut sec).is_ok()
            && u32::from_le_bytes([sec[0], sec[1], sec[2], sec[3]]) == MIKROFS_MAGIC
        {
            return Some(d.clone());
        }
    }
    for d in &disks {
        if d.read_sectors(0, 1, &mut sec).is_err() || sec[510..512] == [0x55, 0xAA] {
            continue;
        }
        if d.sector_count() > 1 && d.read_sectors(1, 1, &mut sec).is_ok() && &sec[..8] == b"EFI PART" {
            continue;
        }
        return Some(d.clone());
    }
    None
}
