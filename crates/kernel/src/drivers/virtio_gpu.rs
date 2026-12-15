//! virtio-gpu driver (2D mode) — modern (virtio 1.0+) PCI transport.
//!
//! Why this exists: the BGA/std-vga path (`framebuffer.rs`) writes pixels into a
//! plain physical LFB that the host has NO explicit signal about — QEMU's display
//! refresh timer must walk a dirty-page bitmap over the WHOLE framebuffer on every
//! tick to discover what changed, and the guest write itself lands on an
//! uncached (NO_CACHE) MMIO mapping, both costs scaling with total screen size
//! regardless of how little actually changed. virtio-gpu replaces that with an
//! explicit protocol: the guest owns an ordinary cacheable RAM buffer (fast to
//! write), and after drawing it tells the host via TWO commands — "here is
//! exactly this rect that changed" — so both the guest-side write and the
//! host-side work are proportional to the damage, not the screen. This is the
//! same "flush only what changed" idea the compositor's damage-rect pipeline
//! already applies at the software level; this driver carries it through to the
//! virtual hardware boundary.
//!
//! virtio-gpu was never a "transitional" device (no legacy I/O-port interface
//! exists in the spec for it) — only the modern, capability-list-based PCI
//! transport is implemented here. We deliberately support ONLY the base 2D
//! command set (CREATE_2D / ATTACH_BACKING / SET_SCANOUT / TRANSFER_TO_HOST_2D /
//! RESOURCE_FLUSH), which needs no feature bits beyond VIRTIO_F_VERSION_1 — no
//! VIRGL (3D), no EDID, no blob resources. Fully polled: we never register an
//! IDT handler or unmask this device's PIC line, so its (unconfigured, NO_VECTOR)
//! INTx line simply stays masked — the same "polled until explicitly wired for
//! interrupts" posture the RTL8139 driver starts in.

use core::sync::atomic::{AtomicU32, AtomicU64, Ordering};
use x86_64::instructions::port::Port;
use x86_64::structures::paging::{Mapper, Page, PageTableFlags, PhysFrame, Size4KiB};
use x86_64::{PhysAddr, VirtAddr};

use crate::kernel::memory;

// ── PCI identity ─────────────────────────────────────────────────────────────
const VENDOR_VIRTIO: u16 = 0x1AF4;
// Modern (non-transitional) device ID = 0x1040 + virtio device-type id; GPU's
// virtio device-type id is 16 (0x10), so 0x1040 + 0x10 = 0x1050. There is no
// legacy/transitional GPU device ID in the spec — this is the only one to match.
const DEVICE_GPU_MODERN: u16 = 0x1050;

// PCI capability IDs / virtio vendor-specific cfg types (virtio-v1.1 §4.1.4).
const PCI_CAP_ID_VENDOR: u8 = 0x09;
const VIRTIO_PCI_CAP_COMMON_CFG: u8 = 1;
const VIRTIO_PCI_CAP_NOTIFY_CFG: u8 = 2;
const VIRTIO_PCI_CAP_ISR_CFG: u8 = 3;
const VIRTIO_PCI_CAP_DEVICE_CFG: u8 = 4;

// Common-cfg field byte offsets (virtio-v1.1 §4.1.4.3, struct virtio_pci_common_cfg).
const CC_DEVICE_FEATURE_SELECT: u64 = 0;
const CC_DEVICE_FEATURE: u64 = 4;
const CC_GUEST_FEATURE_SELECT: u64 = 8;
const CC_GUEST_FEATURE: u64 = 12;
const CC_MSIX_CONFIG: u64 = 16;
const CC_DEVICE_STATUS: u64 = 20;
const CC_QUEUE_SELECT: u64 = 22;
const CC_QUEUE_SIZE: u64 = 24;
const CC_QUEUE_MSIX_VECTOR: u64 = 26;
const CC_QUEUE_ENABLE: u64 = 28;
const CC_QUEUE_NOTIFY_OFF: u64 = 30;
const CC_QUEUE_DESC: u64 = 32;
const CC_QUEUE_AVAIL: u64 = 40;
const CC_QUEUE_USED: u64 = 48;

// Device status bits (virtio-v1.1 §2.1).
const STATUS_ACKNOWLEDGE: u8 = 1;
const STATUS_DRIVER: u8 = 2;
const STATUS_DRIVER_OK: u8 = 4;
const STATUS_FEATURES_OK: u8 = 8;

const VIRTIO_F_VERSION_1: u32 = 1 << 0; // bit 32 of the full 64-bit feature space
const NO_VECTOR: u16 = 0xFFFF;

// Split-virtqueue descriptor flags (virtio-v1.1 §2.7.5).
const DESC_F_NEXT: u16 = 1;
const DESC_F_WRITE: u16 = 2;

const QUEUE_SIZE: u16 = 16; // ample: our commands use at most 2 descriptors

// ── virtio-gpu 2D command set (virtio-v1.1 §5.7.6) ───────────────────────────
const CMD_GET_DISPLAY_INFO: u32 = 0x0100;
const CMD_RESOURCE_CREATE_2D: u32 = 0x0101;
const CMD_RESOURCE_UNREF: u32 = 0x0102;
const CMD_SET_SCANOUT: u32 = 0x0103;
const CMD_RESOURCE_FLUSH: u32 = 0x0104;
const CMD_TRANSFER_TO_HOST_2D: u32 = 0x0105;
const CMD_RESOURCE_ATTACH_BACKING: u32 = 0x0106;
const RESP_OK_NODATA: u32 = 0x1100;
const RESP_OK_DISPLAY_INFO: u32 = 0x1101;
/// `struct virtio_gpu_resp_display_info`: hdr (24) + 16 × {rect (16), enabled, flags}.
const DISPLAY_INFO_LEN: usize = 24 + 16 * 24;

// B8G8R8X8_UNORM: byte order in memory is [B,G,R,X] low→high, which is exactly
// our pixel convention (`0x00RRGGBB` as a little-endian u32 stores as bytes
// [BB, GG, RR, 00]) — no format conversion needed anywhere in the pipeline.
const FORMAT_B8G8R8X8_UNORM: u32 = 2;

/// The resource currently bound to the scanout. A mode change creates the new
/// resource under the other id (1 ↔ 2), switches the scanout to it, then
/// unrefs the old one — so there is never a moment without a valid scanout.
static RESOURCE_ID: AtomicU32 = AtomicU32::new(1);
const SCANOUT_ID: u32 = 0;
fn resource_id() -> u32 {
    RESOURCE_ID.load(Ordering::Relaxed)
}

/// Largest mode the backing buffer is sized for up front (allocated once at
/// init while physical memory is still unfragmented, so a later mode switch
/// never needs a fresh multi-MiB contiguous run). Falls back to the default
/// mode's size if that much contiguous RAM isn't available.
const CAP_W: u32 = 1920;
const CAP_H: u32 = 1200;

// ── Default mode — matches `framebuffer::DEFAULT_W/H` so nothing above this
// driver (mouse cursor bounds, the compositor's assumed geometry) needs to change.
pub const DEFAULT_W: u32 = crate::drivers::framebuffer::DEFAULT_W;
pub const DEFAULT_H: u32 = crate::drivers::framebuffer::DEFAULT_H;

// ── PCI config-space access (this driver's own copy — every driver in this
// kernel keeps a private one; see rtl8139.rs / framebuffer.rs) ───────────────
fn pci_read32(bus: u8, slot: u8, func: u8, offset: u8) -> u32 {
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
    let addr = 0x8000_0000u32
        | ((bus as u32) << 16)
        | ((slot as u32) << 11)
        | ((func as u32) << 8)
        | ((offset as u32) & 0xFC);
    x86_64::instructions::interrupts::without_interrupts(|| unsafe {
        Port::<u32>::new(0xCF8).write(addr);
        Port::<u32>::new(0xCFC).write(value);
    })
}
/// Byte read at an arbitrary config-space offset (the CF8/CFC pair is always
/// dword-granular; sub-dword reads mask/shift the containing dword).
fn pci_read8(bus: u8, slot: u8, func: u8, offset: u8) -> u8 {
    let dword = pci_read32(bus, slot, func, offset & !0x3);
    (dword >> ((offset as u32 & 0x3) * 8)) as u8
}

/// Scan PCI bus 0 for the modern virtio-gpu device. Returns (bus, slot, func).
fn find_gpu() -> Option<(u8, u8, u8)> {
    for slot in 0u8..32 {
        let id = pci_read32(0, slot, 0, 0x00);
        let vendor = (id & 0xFFFF) as u16;
        let device = (id >> 16) as u16;
        if vendor == VENDOR_VIRTIO && device == DEVICE_GPU_MODERN {
            return Some((0, slot, 0));
        }
    }
    None
}

/// One entry parsed from the vendor-specific virtio PCI capability list.
#[derive(Clone, Copy, Default)]
struct VirtioCap {
    bar: u8,
    offset: u32,
    length: u32,
    notify_off_multiplier: u32, // only meaningful for cfg_type == NOTIFY_CFG
}

/// Walk the PCI capability list and collect the four virtio cfg regions we
/// need. Returns None if any is missing (a non-compliant/unexpected device).
fn find_virtio_caps(bus: u8, slot: u8, func: u8) -> Option<(VirtioCap, VirtioCap, VirtioCap, VirtioCap)> {
    let status = pci_read32(bus, slot, func, 0x04) >> 16; // status is the high word at 0x04
    if status & 0x10 == 0 {
        crate::serial_println!("[virtio-gpu] device has no capability list");
        return None;
    }
    let mut common = None;
    let mut notify = None;
    let mut isr = None;
    let mut device = None;

    let mut ptr = pci_read8(bus, slot, func, 0x34) & 0xFC;
    let mut guard = 0; // bounded walk: a corrupt/cyclic list must never hang boot
    while ptr != 0 && guard < 64 {
        guard += 1;
        let cap_id = pci_read8(bus, slot, func, ptr);
        let cap_next = pci_read8(bus, slot, func, ptr + 1);
        if cap_id == PCI_CAP_ID_VENDOR {
            let cfg_type = pci_read8(bus, slot, func, ptr + 3);
            let bar = pci_read8(bus, slot, func, ptr + 4);
            let offset = pci_read32(bus, slot, func, ptr + 8);
            let length = pci_read32(bus, slot, func, ptr + 12);
            let notify_off_multiplier =
                if cfg_type == VIRTIO_PCI_CAP_NOTIFY_CFG { pci_read32(bus, slot, func, ptr + 16) } else { 0 };
            let cap = VirtioCap { bar, offset, length, notify_off_multiplier };
            match cfg_type {
                VIRTIO_PCI_CAP_COMMON_CFG => common = Some(cap),
                VIRTIO_PCI_CAP_NOTIFY_CFG => notify = Some(cap),
                VIRTIO_PCI_CAP_ISR_CFG => isr = Some(cap),
                VIRTIO_PCI_CAP_DEVICE_CFG => device = Some(cap),
                _ => {}
            }
        }
        ptr = cap_next & 0xFC;
    }
    match (common, notify, isr, device) {
        (Some(c), Some(n), Some(i), Some(d)) => Some((c, n, i, d)),
        _ => {
            crate::serial_println!("[virtio-gpu] missing a required cfg capability");
            None
        }
    }
}

/// Physical base of a memory BAR (handling 32- and 64-bit BARs). Returns None
/// for an I/O BAR — every virtio modern cfg region lives in a memory BAR.
fn bar_phys_base(bus: u8, slot: u8, func: u8, bar_index: u8) -> Option<u64> {
    let off = 0x10 + bar_index * 4;
    let lo = pci_read32(bus, slot, func, off);
    if lo & 0x1 != 0 {
        return None; // I/O BAR
    }
    if (lo >> 1) & 0x3 == 0x2 {
        let hi = pci_read32(bus, slot, func, off + 4);
        Some(((hi as u64) << 32) | (lo & 0xFFFF_FFF0) as u64)
    } else {
        Some((lo & 0xFFFF_FFF0) as u64)
    }
}

/// Map `bytes` of MMIO physical memory at `phys` into kernel virtual memory
/// (uncached — these are live device registers, never pixel data). Mirrors
/// `framebuffer::map_lfb`; kept private to this driver rather than shared,
/// matching the project's per-driver-copy convention for this small helper.
fn map_mmio(phys: u64, bytes: u64) -> Option<u64> {
    let phys_off = memory::get_phys_offset();
    if phys_off == 0 {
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

// ── Volatile MMIO helpers (device registers — never plain loads/stores) ─────
#[inline]
unsafe fn mmio_r8(base: u64, off: u64) -> u8 {
    crate::drivers::mmio::read((base + off) as *const u8)
}
#[inline]
unsafe fn mmio_w8(base: u64, off: u64, v: u8) {
    crate::drivers::mmio::write((base + off) as *mut u8, v)
}
#[inline]
unsafe fn mmio_r16(base: u64, off: u64) -> u16 {
    crate::drivers::mmio::read((base + off) as *const u16)
}
#[inline]
unsafe fn mmio_w16(base: u64, off: u64, v: u16) {
    crate::drivers::mmio::write((base + off) as *mut u16, v)
}
#[inline]
unsafe fn mmio_r32(base: u64, off: u64) -> u32 {
    crate::drivers::mmio::read((base + off) as *const u32)
}
#[inline]
unsafe fn mmio_w32(base: u64, off: u64, v: u32) {
    crate::drivers::mmio::write((base + off) as *mut u32, v)
}
#[inline]
unsafe fn mmio_w64(base: u64, off: u64, v: u64) {
    crate::drivers::mmio::write((base + off) as *mut u64, v)
}

// ── Live device state ────────────────────────────────────────────────────────
static COMMON_BASE: AtomicU64 = AtomicU64::new(0);
static NOTIFY_BASE: AtomicU64 = AtomicU64::new(0); // = notify-region base + queue_notify_off*multiplier for queue 0
static DESC_VIRT: AtomicU64 = AtomicU64::new(0);
static AVAIL_VIRT: AtomicU64 = AtomicU64::new(0);
static USED_VIRT: AtomicU64 = AtomicU64::new(0);
static LAST_USED: AtomicU32 = AtomicU32::new(0);
static AVAIL_IDX: AtomicU32 = AtomicU32::new(0);
static CMD_VIRT: AtomicU64 = AtomicU64::new(0);
static CMD_PHYS: AtomicU64 = AtomicU64::new(0);
static RESP_VIRT: AtomicU64 = AtomicU64::new(0);
static RESP_PHYS: AtomicU64 = AtomicU64::new(0);

static FB_VIRT: AtomicU64 = AtomicU64::new(0); // guest-side backing buffer (cacheable RAM)
static FB_PHYS: AtomicU64 = AtomicU64::new(0);
static FB_WIDTH: AtomicU32 = AtomicU32::new(0);
static FB_HEIGHT: AtomicU32 = AtomicU32::new(0);
/// Bytes of backing RAM behind `FB_PHYS` (≥ the current mode's size).
static FB_CAP: AtomicU64 = AtomicU64::new(0);
/// The host's preferred mode from GET_DISPLAY_INFO (0×0 = unknown).
static PREF_W: AtomicU32 = AtomicU32::new(0);
static PREF_H: AtomicU32 = AtomicU32::new(0);
/// Serializes mode switches (they rebind the scanout and the global geometry).
static MODE_LOCK: spin::Mutex<()> = spin::Mutex::new(());
static ACTIVE: core::sync::atomic::AtomicBool = core::sync::atomic::AtomicBool::new(false);
/// Set when a command times out: the queue indices may no longer match the
/// device's, so the device is never driven again (callers fall back via `is_active`).
static WEDGED: core::sync::atomic::AtomicBool = core::sync::atomic::AtomicBool::new(false);
/// Serializes `send_cmd`: the command/response pages, descriptor slots 0/1 and the
/// AVAIL_IDX/LAST_USED counters are global, so only one request may be in flight.
static CMD_LOCK: spin::Mutex<()> = spin::Mutex::new(());
/// The controlq interrupts on completion (aarch64: MSI-X/MSI/INTx through
/// the GIC): command waits sleep instead of spinning.
static IRQ_ON: core::sync::atomic::AtomicBool = core::sync::atomic::AtomicBool::new(false);
/// ISR-status register when on INTx (reading it drops the line), else 0.
#[cfg(target_arch = "aarch64")]
static ISR_ADDR: AtomicU64 = AtomicU64::new(0);

#[cfg(target_arch = "aarch64")]
fn on_irq() {
    let isr = ISR_ADDR.load(Ordering::Relaxed);
    if isr != 0 {
        unsafe { mmio_r8(isr, 0) };
    }
}

/// Hook the device's interrupt; true = MSI-X (queue vector 0 to program).
#[cfg(target_arch = "aarch64")]
fn attach_irq(bus: u8, slot: u8, func: u8, isr: Option<VirtioCap>) -> Option<bool> {
    use crate::arm64::msi::{attach, Mode};
    let d = crate::drivers::pci::find(|d| d.bus == bus && d.dev == slot && d.func == func)?;
    let isr_va = isr.and_then(|c| {
        let phys = bar_phys_base(bus, slot, func, c.bar)?;
        Some(map_mmio(phys, (c.offset + c.length) as u64)? + c.offset as u64)
    });
    let irq = attach(&d, "virtio-gpu", isr_va.is_some(), on_irq)?;
    if irq.mode == Mode::Intx {
        ISR_ADDR.store(isr_va.unwrap_or(0), Ordering::Relaxed);
    }
    IRQ_ON.store(true, Ordering::Relaxed);
    Some(irq.mode == Mode::MsiX)
}

#[cfg(not(target_arch = "aarch64"))]
fn attach_irq(_bus: u8, _slot: u8, _func: u8, _isr: Option<VirtioCap>) -> Option<bool> {
    None
}

/// Wait for the used ring to move past `last`; false on timeout.
fn wait_used(used: u64, last: u16) -> bool {
    let moved = || unsafe { crate::drivers::mmio::read((used + 2) as *const u16) } != last;
    #[cfg(target_arch = "aarch64")]
    if IRQ_ON.load(Ordering::Relaxed) {
        return crate::arm64::msi::wait(5000, true, moved);
    }
    let mut spins = 0u64;
    while !moved() {
        spins += 1;
        if spins > 50_000_000 {
            return false;
        }
        core::hint::spin_loop();
    }
    true
}
static INIT_DONE: core::sync::atomic::AtomicBool = core::sync::atomic::AtomicBool::new(false);

const CMD_CAP: usize = 256; // largest command we send (attach_backing) is 48 bytes
const RESP_CAP: usize = 512; // largest response (display info) is 408 bytes

pub fn is_active() -> bool {
    ACTIVE.load(Ordering::Relaxed)
}
pub fn width() -> u32 {
    FB_WIDTH.load(Ordering::Relaxed)
}
pub fn height() -> u32 {
    FB_HEIGHT.load(Ordering::Relaxed)
}
pub fn pitch() -> u32 {
    width() * 4
}
pub fn phys_base() -> u64 {
    FB_PHYS.load(Ordering::Relaxed)
}
pub fn size_bytes() -> u64 {
    (pitch() as u64) * (height() as u64)
}
#[inline]
fn fb_ptr() -> Option<*mut u32> {
    let v = FB_VIRT.load(Ordering::Relaxed);
    if v == 0 {
        None
    } else {
        Some(v as *mut u32)
    }
}

/// Read a pixel back from the guest-side backing buffer.
pub fn get_pixel(x: u32, y: u32) -> u32 {
    let (w, h) = (width(), height());
    if x >= w || y >= h {
        return 0;
    }
    match fb_ptr() {
        Some(p) => unsafe { *p.add((y * w + x) as usize) },
        None => 0,
    }
}
pub fn put_pixel(x: u32, y: u32, color: u32) {
    let (w, h) = (width(), height());
    if x >= w || y >= h {
        return;
    }
    if let Some(p) = fb_ptr() {
        unsafe { *p.add((y * w + x) as usize) = color; }
    }
}
pub fn fill_rect(x: u32, y: u32, rw: u32, rh: u32, color: u32) {
    let (w, h) = (width(), height());
    let p = match fb_ptr() {
        Some(p) => p,
        None => return,
    };
    if x >= w || y >= h {
        return;
    }
    let x1 = x.saturating_add(rw).min(w);
    let y1 = y.saturating_add(rh).min(h);
    for yy in y..y1 {
        let row = (yy * w) as usize;
        for xx in x..x1 {
            unsafe { *p.add(row + xx as usize) = color; }
        }
    }
}
pub fn clear(color: u32) {
    fill_rect(0, 0, width(), height(), color);
}
pub fn blit(x: u32, y: u32, bw: u32, bh: u32, pixels: &[u32]) {
    let (w, h) = (width(), height());
    if bw == 0 || bh == 0 || x >= w || y >= h {
        return;
    }
    let p = match fb_ptr() {
        Some(p) => p,
        None => return,
    };
    let vis_cols = core::cmp::min(bw, w - x) as usize;
    let vis_rows = core::cmp::min(bh, h - y) as usize;
    let bw = bw as usize;
    let (x, y) = (x as usize, y as usize);
    for row in 0..vis_rows {
        let src_row = row * bw;
        let dst_row = (y + row) * w as usize;
        for col in 0..vis_cols {
            let idx = src_row + col;
            if idx >= pixels.len() {
                break;
            }
            unsafe { *p.add(dst_row + x + col) = pixels[idx]; }
        }
    }
}

/// Send one command (already fully built) and wait for the device's response.
/// `resp_min` is the minimum expected response length (e.g. 24 for a bare
/// `virtio_gpu_ctrl_hdr`). Returns the response's `type` field, or None on
/// timeout/short-response (never panics — a wedged device degrades to "the
/// screen stops updating," not a kernel hang or fault).
fn send_cmd(cmd: &[u8], resp_min: usize) -> Option<u32> {
    send_cmd_out(cmd, resp_min, &mut [])
}

/// `send_cmd`, also copying the first `out.len()` response bytes into `out`.
fn send_cmd_out(cmd: &[u8], resp_min: usize, out: &mut [u8]) -> Option<u32> {
    if cmd.len() > CMD_CAP || resp_min > RESP_CAP || out.len() > RESP_CAP {
        return None;
    }
    let _guard = CMD_LOCK.lock();
    if WEDGED.load(Ordering::Acquire) {
        return None;
    }
    let cmd_virt = CMD_VIRT.load(Ordering::Relaxed);
    let cmd_phys = CMD_PHYS.load(Ordering::Relaxed);
    let resp_virt = RESP_VIRT.load(Ordering::Relaxed);
    let resp_phys = RESP_PHYS.load(Ordering::Relaxed);
    let desc = DESC_VIRT.load(Ordering::Relaxed);
    let avail = AVAIL_VIRT.load(Ordering::Relaxed);
    let used = USED_VIRT.load(Ordering::Relaxed);
    if cmd_virt == 0 || desc == 0 || avail == 0 || used == 0 {
        return None;
    }

    unsafe {
        core::ptr::copy_nonoverlapping(cmd.as_ptr(), cmd_virt as *mut u8, cmd.len());
        core::ptr::write_bytes(resp_virt as *mut u8, 0, RESP_CAP);

        // Two-descriptor chain: [0] device-readable command, [1] device-writable
        // response. Always the same two slots (0 and 1) — the driver only ever
        // has one request in flight at a time (synchronous, polled).
        let d0 = desc + 0 * 16;
        let d1 = desc + 1 * 16;
        crate::drivers::mmio::write(d0 as *mut u64, cmd_phys);
        crate::drivers::mmio::write((d0 + 8) as *mut u32, cmd.len() as u32);
        crate::drivers::mmio::write((d0 + 12) as *mut u16, DESC_F_NEXT);
        crate::drivers::mmio::write((d0 + 14) as *mut u16, 1);
        crate::drivers::mmio::write(d1 as *mut u64, resp_phys);
        crate::drivers::mmio::write((d1 + 8) as *mut u32, RESP_CAP as u32);
        crate::drivers::mmio::write((d1 + 12) as *mut u16, DESC_F_WRITE);
        crate::drivers::mmio::write((d1 + 14) as *mut u16, 0);

        let slot = AVAIL_IDX.load(Ordering::Relaxed) as u16;
        let ring_off = avail + 4 + (slot as u64 % QUEUE_SIZE as u64) * 2;
        crate::drivers::mmio::write(ring_off as *mut u16, 0); // head descriptor = 0
        let new_idx = slot.wrapping_add(1);
        crate::drivers::mmio::write((avail + 2) as *mut u16, new_idx);
        AVAIL_IDX.store(new_idx as u32, Ordering::Relaxed);

        // Notify: kick queue 0. A full memory fence between publishing the avail
        // ring update and the doorbell write keeps the device from observing a
        // stale ring (CMD_LOCK keeps this the only request in flight).
        core::sync::atomic::fence(Ordering::SeqCst);
        let notify_base = NOTIFY_BASE.load(Ordering::Relaxed);
        if notify_base != 0 {
            mmio_w16(notify_base, 0, 0); // queue index 0
        }

        // Poll the used ring. Bounded spin (matches rtl8139's polling style) —
        // a wedged/absent device must never hang boot.
        let last = LAST_USED.load(Ordering::Relaxed);
        // The device's used idx is a free-running u16; compare in that width.
        if !wait_used(used, last as u16) {
            // The request is still outstanding, so LAST_USED/AVAIL_IDX can no
            // longer be trusted: retire the device rather than desync later.
            WEDGED.store(true, Ordering::Release);
            ACTIVE.store(false, Ordering::SeqCst);
            crate::serial_println!("[virtio-gpu] command timed out waiting for the device; disabling");
            return None;
        }
        LAST_USED.store(last.wrapping_add(1), Ordering::Relaxed);
        let elem = used + 4 + (last as u64 % QUEUE_SIZE as u64) * 8;
        let resp_len = crate::drivers::mmio::read((elem + 4) as *const u32) as usize;
        if resp_len < resp_min {
            crate::serial_println!("[virtio-gpu] short response ({} < {})", resp_len, resp_min);
            return None;
        }
        let n = out.len().min(resp_len);
        for (i, b) in out.iter_mut().enumerate().take(n) {
            *b = crate::drivers::mmio::read((resp_virt + i as u64) as *const u8);
        }
        Some(crate::drivers::mmio::read(resp_virt as *const u32))
    }
}

/// Little-endian command builder — every virtio-gpu struct field is explicit
/// LE, so this avoids depending on host byte order (matches the rest of the
/// kernel's wire-format code, e.g. `wsproto::Msg` in the GUI crate).
struct Cmd {
    buf: [u8; CMD_CAP],
    len: usize,
}
impl Cmd {
    fn new() -> Self {
        Cmd { buf: [0; CMD_CAP], len: 0 }
    }
    fn u32(&mut self, v: u32) {
        self.buf[self.len..self.len + 4].copy_from_slice(&v.to_le_bytes());
        self.len += 4;
    }
    fn u64(&mut self, v: u64) {
        self.buf[self.len..self.len + 8].copy_from_slice(&v.to_le_bytes());
        self.len += 8;
    }
    /// `virtio_gpu_ctrl_hdr`: type, flags=0, fence_id=0, ctx_id=0, ring_idx+pad=0.
    fn hdr(&mut self, cmd_type: u32) {
        self.u32(cmd_type);
        self.u32(0);
        self.u64(0);
        self.u32(0);
        self.u32(0);
    }
    fn as_slice(&self) -> &[u8] {
        &self.buf[..self.len]
    }
}

fn cmd_resource_create_2d(resource_id: u32, w: u32, h: u32) -> Option<u32> {
    let mut c = Cmd::new();
    c.hdr(CMD_RESOURCE_CREATE_2D);
    c.u32(resource_id);
    c.u32(FORMAT_B8G8R8X8_UNORM);
    c.u32(w);
    c.u32(h);
    send_cmd(c.as_slice(), 24)
}

fn cmd_resource_unref(resource_id: u32) -> Option<u32> {
    let mut c = Cmd::new();
    c.hdr(CMD_RESOURCE_UNREF);
    c.u32(resource_id);
    c.u32(0);
    send_cmd(c.as_slice(), 24)
}

/// GET_DISPLAY_INFO: the host's preferred geometry for scanout 0 (QEMU
/// reports the window size, or the `xres`/`yres` device properties), if the
/// scanout is enabled.
fn cmd_get_display_info() -> Option<(u32, u32)> {
    let mut c = Cmd::new();
    c.hdr(CMD_GET_DISPLAY_INFO);
    let mut resp = [0u8; DISPLAY_INFO_LEN];
    if send_cmd_out(c.as_slice(), DISPLAY_INFO_LEN, &mut resp)? != RESP_OK_DISPLAY_INFO {
        return None;
    }
    let rd = |o: usize| u32::from_le_bytes([resp[o], resp[o + 1], resp[o + 2], resp[o + 3]]);
    // pmodes[0] = { rect {x, y, width, height}, enabled, flags } at offset 24.
    let (w, h, enabled) = (rd(24 + 8), rd(24 + 12), rd(24 + 16));
    if enabled != 0 && w >= 320 && h >= 200 && w <= 8192 && h <= 8192 {
        Some((w, h))
    } else {
        None
    }
}

fn cmd_attach_backing(resource_id: u32, phys: u64, len: u32) -> Option<u32> {
    let mut c = Cmd::new();
    c.hdr(CMD_RESOURCE_ATTACH_BACKING);
    c.u32(resource_id);
    c.u32(1); // nr_entries
    c.u64(phys);
    c.u32(len);
    c.u32(0); // mem_entry padding
    send_cmd(c.as_slice(), 24)
}

fn cmd_set_scanout(scanout_id: u32, resource_id: u32, w: u32, h: u32) -> Option<u32> {
    let mut c = Cmd::new();
    c.hdr(CMD_SET_SCANOUT);
    c.u32(0);
    c.u32(0);
    c.u32(w);
    c.u32(h); // virtio_gpu_rect {x,y,width,height}
    c.u32(scanout_id);
    c.u32(resource_id);
    send_cmd(c.as_slice(), 24)
}

/// Flush a rect: TRANSFER_TO_HOST_2D (guest RAM → host-side resource copy) then
/// RESOURCE_FLUSH (host-side resource → scanout). This IS the explicit-damage
/// primitive that replaces the BGA path's implicit whole-buffer dirty scan.
pub fn flush_rect(x: u32, y: u32, w: u32, h: u32) -> bool {
    if !is_active() {
        return false;
    }
    let (sw, sh) = (width(), height());
    let x1 = x.saturating_add(w).min(sw);
    let y1 = y.saturating_add(h).min(sh);
    if x >= x1 || y >= y1 {
        return true; // empty/off-screen rect — nothing to do, not an error
    }
    let (rw, rh) = (x1 - x, y1 - y);
    let offset = (y as u64) * (pitch() as u64) + (x as u64) * 4;

    let mut t = Cmd::new();
    t.hdr(CMD_TRANSFER_TO_HOST_2D);
    t.u32(x);
    t.u32(y);
    t.u32(rw);
    t.u32(rh);
    t.u64(offset);
    t.u32(resource_id());
    t.u32(0);
    match send_cmd(t.as_slice(), 24) {
        Some(RESP_OK_NODATA) => {}
        _ => return false,
    }

    let mut f = Cmd::new();
    f.hdr(CMD_RESOURCE_FLUSH);
    f.u32(x);
    f.u32(y);
    f.u32(rw);
    f.u32(rh);
    f.u32(resource_id());
    f.u32(0);
    matches!(send_cmd(f.as_slice(), 24), Some(RESP_OK_NODATA))
}

/// Probe for a virtio-gpu device, bring it up, and set a `DEFAULT_W`×`DEFAULT_H`
/// scanout backed by ordinary guest RAM. Idempotent like `framebuffer::init`.
pub fn init() -> bool {
    if INIT_DONE
        .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
        .is_err()
    {
        return is_active();
    }
    if init_inner() {
        true
    } else {
        INIT_DONE.store(false, Ordering::Release);
        false
    }
}

fn init_inner() -> bool {
    let Some((bus, slot, func)) = find_gpu() else {
        crate::serial_println!("[virtio-gpu] no device found");
        return false;
    };
    let Some((common_cap, notify_cap, isr_cap, _device_cap)) = find_virtio_caps(bus, slot, func) else {
        return false;
    };

    // Memory-space + bus-master enable (the device is otherwise inert — its BARs
    // don't even decode until we set these, same as the framebuffer LFB's BAR).
    let pci_cmd = pci_read32(bus, slot, func, 0x04);
    pci_write32(bus, slot, func, 0x04, pci_cmd | 0x06);

    let Some(common_bar_phys) = bar_phys_base(bus, slot, func, common_cap.bar) else {
        crate::serial_println!("[virtio-gpu] common-cfg BAR is not a memory BAR");
        return false;
    };
    let Some(common_virt) = map_mmio(common_bar_phys, (common_cap.offset + common_cap.length) as u64) else {
        crate::serial_println!("[virtio-gpu] failed to map common-cfg BAR");
        return false;
    };
    let common = common_virt + common_cap.offset as u64;

    let Some(notify_bar_phys) = bar_phys_base(bus, slot, func, notify_cap.bar) else {
        crate::serial_println!("[virtio-gpu] notify-cfg BAR is not a memory BAR");
        return false;
    };
    let Some(notify_virt) = map_mmio(notify_bar_phys, (notify_cap.offset + notify_cap.length) as u64) else {
        crate::serial_println!("[virtio-gpu] failed to map notify-cfg BAR");
        return false;
    };

    unsafe {
        // Standard virtio device init sequence (virtio-v1.1 §3.1.1).
        mmio_w8(common, CC_DEVICE_STATUS, 0); // reset
        mmio_w8(common, CC_DEVICE_STATUS, STATUS_ACKNOWLEDGE);
        mmio_w8(common, CC_DEVICE_STATUS, STATUS_ACKNOWLEDGE | STATUS_DRIVER);

        // Feature negotiation: only VIRTIO_F_VERSION_1 (bit 32 → word index 1,
        // bit 0). No 2D command needs anything beyond it.
        mmio_w32(common, CC_DEVICE_FEATURE_SELECT, 1);
        let hi = mmio_r32(common, CC_DEVICE_FEATURE);
        if hi & VIRTIO_F_VERSION_1 == 0 {
            crate::serial_println!("[virtio-gpu] device does not offer VIRTIO_F_VERSION_1");
            mmio_w8(common, CC_DEVICE_STATUS, 0x80); // FAILED
            return false;
        }
        mmio_w32(common, CC_GUEST_FEATURE_SELECT, 1);
        mmio_w32(common, CC_GUEST_FEATURE, VIRTIO_F_VERSION_1);
        mmio_w32(common, CC_GUEST_FEATURE_SELECT, 0);
        mmio_w32(common, CC_GUEST_FEATURE, 0);

        mmio_w8(common, CC_DEVICE_STATUS, STATUS_ACKNOWLEDGE | STATUS_DRIVER | STATUS_FEATURES_OK);
        let status = mmio_r8(common, CC_DEVICE_STATUS);
        if status & STATUS_FEATURES_OK == 0 {
            crate::serial_println!("[virtio-gpu] device rejected our feature subset");
            return false;
        }

        mmio_w16(common, CC_MSIX_CONFIG, NO_VECTOR); // no config-change interrupts

        // Queue 0 (controlq). Select it, then read the notify offset before
        // anything else touches queue_select.
        mmio_w16(common, CC_QUEUE_SELECT, 0);
        let dev_qsize = mmio_r16(common, CC_QUEUE_SIZE);
        if dev_qsize == 0 {
            crate::serial_println!("[virtio-gpu] controlq unavailable (size 0)");
            return false;
        }
        let qsize = dev_qsize.min(QUEUE_SIZE);
        mmio_w16(common, CC_QUEUE_SIZE, qsize);
        // Interrupt for the controlq (MSI-X vector 0), else polled.
        match attach_irq(bus, slot, func, Some(isr_cap)) {
            Some(true) => {
                mmio_w16(common, CC_QUEUE_MSIX_VECTOR, 0);
                if mmio_r16(common, CC_QUEUE_MSIX_VECTOR) != 0 {
                    IRQ_ON.store(false, Ordering::Relaxed);
                }
            }
            _ => mmio_w16(common, CC_QUEUE_MSIX_VECTOR, NO_VECTOR),
        }
        let notify_off = mmio_r16(common, CC_QUEUE_NOTIFY_OFF);

        // Descriptor/avail/used rings — one dedicated page each (all comfortably
        // fit QUEUE_SIZE=16 entries; see the field-size comments in the module
        // doc). `alloc_dma` zero-fills, so avail.idx/used.idx start at 0.
        let (desc_phys, desc_virt) = match memory::alloc_dma(1) {
            Some(p) => p,
            None => {
                crate::serial_println!("[virtio-gpu] failed to allocate descriptor table");
                return false;
            }
        };
        let (avail_phys, avail_virt) = match memory::alloc_dma(1) {
            Some(p) => p,
            None => {
                crate::serial_println!("[virtio-gpu] failed to allocate avail ring");
                return false;
            }
        };
        let (used_phys, used_virt) = match memory::alloc_dma(1) {
            Some(p) => p,
            None => {
                crate::serial_println!("[virtio-gpu] failed to allocate used ring");
                return false;
            }
        };
        mmio_w64(common, CC_QUEUE_DESC, desc_phys);
        mmio_w64(common, CC_QUEUE_AVAIL, avail_phys);
        mmio_w64(common, CC_QUEUE_USED, used_phys);
        mmio_w16(common, CC_QUEUE_ENABLE, 1);

        mmio_w8(common, CC_DEVICE_STATUS, STATUS_ACKNOWLEDGE | STATUS_DRIVER | STATUS_FEATURES_OK | STATUS_DRIVER_OK);

        COMMON_BASE.store(common, Ordering::Relaxed);
        NOTIFY_BASE.store(notify_virt + notify_cap.offset as u64 + (notify_off as u64) * (notify_cap.notify_off_multiplier as u64), Ordering::Relaxed);
        DESC_VIRT.store(desc_virt, Ordering::Relaxed);
        AVAIL_VIRT.store(avail_virt, Ordering::Relaxed);
        USED_VIRT.store(used_virt, Ordering::Relaxed);

        // Command/response scratch pages, reused for every synchronous request.
        let (cmd_phys, cmd_virt) = match memory::alloc_dma(1) {
            Some(p) => p,
            None => {
                crate::serial_println!("[virtio-gpu] failed to allocate command scratch page");
                return false;
            }
        };
        let (resp_phys, resp_virt) = match memory::alloc_dma(1) {
            Some(p) => p,
            None => {
                crate::serial_println!("[virtio-gpu] failed to allocate response scratch page");
                return false;
            }
        };
        CMD_VIRT.store(cmd_virt, Ordering::Relaxed);
        CMD_PHYS.store(cmd_phys, Ordering::Relaxed);
        RESP_VIRT.store(resp_virt, Ordering::Relaxed);
        RESP_PHYS.store(resp_phys, Ordering::Relaxed);
    }

    // The guest-side pixel backing buffer: ordinary cacheable RAM (unlike the
    // BGA path's uncached LFB mapping — every compositor write here is a normal
    // memory store, no MMIO cost per write at all).
    let w = DEFAULT_W;
    let h = DEFAULT_H;
    let bytes = (w as u64) * (h as u64) * 4;
    if let Some((pw, ph)) = cmd_get_display_info() {
        PREF_W.store(pw, Ordering::Relaxed);
        PREF_H.store(ph, Ordering::Relaxed);
        crate::serial_println!("[virtio-gpu] host preferred mode {}x{}", pw, ph);
    }
    // Size the backing for the largest mode we offer (see CAP_W/CAP_H), so a
    // later mode switch reuses it; fall back to just the default mode.
    let cap_bytes = (CAP_W as u64) * (CAP_H as u64) * 4;
    let (fb_phys, fb_virt, cap) = match memory::alloc_dma(((cap_bytes + 0xFFF) / 0x1000) as usize) {
        Some((p, v)) => (p, v, cap_bytes),
        None => match memory::alloc_dma(((bytes + 0xFFF) / 0x1000) as usize) {
            Some((p, v)) => (p, v, bytes),
            None => {
                crate::serial_println!("[virtio-gpu] failed to allocate the {} MiB backing buffer (contiguous)", bytes / (1024 * 1024));
                return false;
            }
        },
    };
    FB_CAP.store(cap, Ordering::SeqCst);

    match cmd_resource_create_2d(resource_id(), w, h) {
        Some(RESP_OK_NODATA) => {}
        _ => {
            crate::serial_println!("[virtio-gpu] RESOURCE_CREATE_2D failed");
            return false;
        }
    }
    match cmd_attach_backing(resource_id(), fb_phys, bytes as u32) {
        Some(RESP_OK_NODATA) => {}
        _ => {
            crate::serial_println!("[virtio-gpu] RESOURCE_ATTACH_BACKING failed");
            return false;
        }
    }
    match cmd_set_scanout(SCANOUT_ID, resource_id(), w, h) {
        Some(RESP_OK_NODATA) => {}
        _ => {
            crate::serial_println!("[virtio-gpu] SET_SCANOUT failed");
            return false;
        }
    }

    FB_PHYS.store(fb_phys, Ordering::SeqCst);
    FB_WIDTH.store(w, Ordering::SeqCst);
    FB_HEIGHT.store(h, Ordering::SeqCst);
    FB_VIRT.store(fb_virt, Ordering::SeqCst);
    ACTIVE.store(true, Ordering::SeqCst);

    crate::serial_println!(
        "[virtio-gpu] scanout {}x{}x32 up (resource id={}, backing @ phys {:#x}, controlq depth={})",
        w, h, resource_id(), fb_phys, QUEUE_SIZE
    );
    // First frame is all-black RAM until something draws — flush it once so the
    // scanout shows a defined (black) picture instead of undefined host memory.
    flush_rect(0, 0, w, h);
    true
}

/// The host's preferred mode (GET_DISPLAY_INFO at init), if it reported one.
pub fn preferred_mode() -> Option<(u32, u32)> {
    let (w, h) = (PREF_W.load(Ordering::Relaxed), PREF_H.load(Ordering::Relaxed));
    if w == 0 || h == 0 {
        None
    } else {
        Some((w, h))
    }
}

/// Bytes of backing RAM available for a mode (modes larger than this are not
/// offered — see `CAP_W`/`CAP_H`).
pub fn capacity_bytes() -> u64 {
    FB_CAP.load(Ordering::Relaxed)
}

/// Switch scanout 0 to a `w`×`h` mode: create a new 2D resource of that size
/// backed by the (already large enough) guest buffer, point the scanout at it,
/// then drop the old resource. The guest buffer is cleared to black and fully
/// flushed so the first frame is defined. Returns false (leaving the old mode
/// in place) if the mode doesn't fit the backing or the device refuses.
pub fn set_mode(w: u32, h: u32) -> bool {
    if !is_active() || w == 0 || h == 0 {
        return false;
    }
    let _g = MODE_LOCK.lock();
    let bytes = (w as u64) * (h as u64) * 4;
    if bytes > FB_CAP.load(Ordering::Relaxed) {
        return false;
    }
    if w == width() && h == height() {
        return true;
    }
    let old = resource_id();
    let new = if old == 1 { 2 } else { 1 };
    let phys = FB_PHYS.load(Ordering::Relaxed);
    if cmd_resource_create_2d(new, w, h) != Some(RESP_OK_NODATA) {
        crate::serial_println!("[virtio-gpu] mode {}x{}: RESOURCE_CREATE_2D failed", w, h);
        return false;
    }
    if cmd_attach_backing(new, phys, bytes as u32) != Some(RESP_OK_NODATA) {
        let _ = cmd_resource_unref(new);
        crate::serial_println!("[virtio-gpu] mode {}x{}: ATTACH_BACKING failed", w, h);
        return false;
    }
    // Readers (flush_rect / the drawing helpers) gate on ACTIVE: park them
    // while the geometry changes so none indexes with mismatched w/h.
    ACTIVE.store(false, Ordering::SeqCst);
    let virt = FB_VIRT.load(Ordering::Relaxed);
    if virt != 0 {
        unsafe { core::ptr::write_bytes(virt as *mut u8, 0, bytes as usize) };
    }
    if cmd_set_scanout(SCANOUT_ID, new, w, h) != Some(RESP_OK_NODATA) {
        let _ = cmd_resource_unref(new);
        ACTIVE.store(!WEDGED.load(Ordering::Acquire), Ordering::SeqCst);
        crate::serial_println!("[virtio-gpu] mode {}x{}: SET_SCANOUT failed", w, h);
        return false;
    }
    RESOURCE_ID.store(new, Ordering::SeqCst);
    let _ = cmd_resource_unref(old);
    FB_WIDTH.store(w, Ordering::SeqCst);
    FB_HEIGHT.store(h, Ordering::SeqCst);
    ACTIVE.store(true, Ordering::SeqCst);
    crate::serial_println!("[virtio-gpu] scanout switched to {}x{} (resource id={})", w, h, new);
    flush_rect(0, 0, w, h);
    true
}
