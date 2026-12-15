//! Linear framebuffer driver via the Bochs/QEMU VBE (BGA) display device.
//!
//! `bootloader` 0.9 brings the kernel up in VGA *text* mode — there is no
//! linear framebuffer in `BootInfo`. To get real graphics we drive the Bochs
//! Graphics Adapter that QEMU's default `-vga std` exposes: find the display
//! device on the PCI bus, read its linear-framebuffer BAR, program a graphics
//! mode through the BGA index/data registers, map the framebuffer into kernel
//! virtual memory, and draw 32-bit pixels into it.
//!
//! This is the foundation every higher GUI layer (compositor, window manager,
//! toolkit) renders through.
//!
//! ## The virtio-gpu backend
//!
//! `init()` now tries [`super::virtio_gpu`] FIRST and only falls back to this
//! BGA path if no virtio-gpu device is present (e.g. `-vga std` without
//! `-device virtio-gpu-pci`). virtio-gpu gives the guest an ordinary cacheable
//! RAM buffer to draw into (instead of an uncached MMIO LFB) and an explicit
//! "this rect changed" flush primitive (instead of relying on the host to
//! rediscover changes by scanning a dirty-page bitmap over the whole screen
//! every refresh tick) — see `virtio_gpu.rs` for the full rationale.
//!
//! Every accessor below (`is_active`/`width`/`height`/`pitch`/`phys_base`/
//! `size_bytes`/`fb_ptr`) checks the virtio backend first so the drawing
//! primitives (`blit`/`fill_rect`/`clear`/`get_pixel`/`put_pixel`/
//! `draw_demo_desktop`) work unmodified against whichever backend is live —
//! callers never need to know which one is active.

use core::sync::atomic::{AtomicU32, AtomicU64, Ordering};
use x86_64::instructions::port::Port;
use x86_64::structures::paging::{Mapper, Page, PageTableFlags, PhysFrame, Size4KiB};
use x86_64::{PhysAddr, VirtAddr};

// ── BGA registers (Bochs Graphics Adapter) ─────────────────────────────────
const VBE_DISPI_IOPORT_INDEX: u16 = 0x01CE;
const VBE_DISPI_IOPORT_DATA: u16 = 0x01CF;
const VBE_DISPI_INDEX_ID: u16 = 0;
const VBE_DISPI_INDEX_XRES: u16 = 1;
const VBE_DISPI_INDEX_YRES: u16 = 2;
const VBE_DISPI_INDEX_BPP: u16 = 3;
const VBE_DISPI_INDEX_ENABLE: u16 = 4;
const VBE_DISPI_INDEX_VIDEO_MEMORY_64K: u16 = 0x0A;
const VBE_DISPI_ENABLED: u16 = 0x01;
const VBE_DISPI_GETCAPS: u16 = 0x02;
const VBE_DISPI_LFB_ENABLED: u16 = 0x40;

// BGA hardware-ID register values. A real Bochs Graphics Adapter answers the ID
// register (index 0) with one of 0xB0C0..=0xB0C5 — anything else is NOT a BGA and
// must never be programmed as one.
const VBE_DISPI_ID_LO: u16 = 0xB0C0;
const VBE_DISPI_ID_HI: u16 = 0xB0C5;

// Known BGA-implementing display devices. We match ONLY these exact PCI identities
// — never a generic display-class fallback. Treating an arbitrary display
// controller as a Bochs adapter would interpret its BAR0 as an LFB and write
// through the BGA index/data ports, which on unrelated hardware can map or clobber
// unrelated physical resources.
//   0x1234:0x1111 — QEMU std-vga / Bochs
//   0x80EE:0xBEEF — VirtualBox (BGA-compatible)
const BGA_PCI_IDS: &[(u16, u16)] = &[(0x1234, 0x1111), (0x80EE, 0xBEEF)];

// ── Framebuffer state ───────────────────────────────────────────────────────
static FB_VIRT: AtomicU64 = AtomicU64::new(0);
static FB_PHYS: AtomicU64 = AtomicU64::new(0); // LFB physical base (for user mmap)
static FB_WIDTH: AtomicU32 = AtomicU32::new(0);
static FB_HEIGHT: AtomicU32 = AtomicU32::new(0);
static FB_PITCH: AtomicU32 = AtomicU32::new(0); // bytes per scanline
/// BGA limits read at init (GETCAPS max resolution, VRAM size in bytes).
static BGA_MAX_W: AtomicU32 = AtomicU32::new(0);
static BGA_MAX_H: AtomicU32 = AtomicU32::new(0);
static BGA_VRAM: AtomicU64 = AtomicU64::new(0);
/// Serializes BGA mode switches.
static BGA_MODE_LOCK: spin::Mutex<()> = spin::Mutex::new(());

/// The standard modes offered on top of the backend's preferred one
/// (`modes()` filters them by what the active backend can actually drive).
const STANDARD_MODES: [(u32, u32); 13] = [
    (640, 480),
    (800, 600),
    (1024, 768),
    (1152, 864),
    (1280, 720),
    (1280, 800),
    (1280, 1024),
    (1366, 768),
    (1440, 900),
    (1600, 900),
    (1680, 1050),
    (1920, 1080),
    (1920, 1200),
];

/// Default mode. 32-bit BGRA (little-endian 0x00RRGGBB).
pub const DEFAULT_W: u32 = 1024;
pub const DEFAULT_H: u32 = 768;

// ── Port I/O helpers ────────────────────────────────────────────────────────
fn bga_write(index: u16, value: u16) {
    unsafe {
        Port::<u16>::new(VBE_DISPI_IOPORT_INDEX).write(index);
        Port::<u16>::new(VBE_DISPI_IOPORT_DATA).write(value);
    }
}

fn bga_read(index: u16) -> u16 {
    unsafe {
        Port::<u16>::new(VBE_DISPI_IOPORT_INDEX).write(index);
        Port::<u16>::new(VBE_DISPI_IOPORT_DATA).read()
    }
}

/// True only if a real Bochs Graphics Adapter answers the BGA ID register. This is
/// the gate that lets us safely program the BGA mode registers and trust BAR0 as a
/// linear framebuffer; without it we could be poking the index/data ports of an
/// unrelated device.
fn bga_present() -> bool {
    let id = bga_read(VBE_DISPI_INDEX_ID);
    (VBE_DISPI_ID_LO..=VBE_DISPI_ID_HI).contains(&id)
}

fn pci_read32(bus: u8, slot: u8, func: u8, offset: u8) -> u32 {
    let addr = 0x8000_0000
        | ((bus as u32) << 16)
        | ((slot as u32) << 11)
        | ((func as u32) << 8)
        | ((offset as u32) & 0xFC);
    // The CF8 (address) + CFC (data) pair is stateful: an interrupt handler that
    // does its own PCI access between our two ports would retarget CF8 and we'd read
    // the wrong device. Keep the address/data sequence atomic w.r.t. this CPU.
    x86_64::instructions::interrupts::without_interrupts(|| unsafe {
        Port::<u32>::new(0xCF8).write(addr);
        Port::<u32>::new(0xCFC).read()
    })
}

/// Scan PCI bus 0 for a *known* Bochs Graphics Adapter and return its
/// (bus, slot, func). Matches ONLY the exact BGA-implementing PCI identities — no
/// generic display-class fallback — because everything downstream (BGA register
/// programming, BAR0-as-LFB) is only valid for a real BGA. An arbitrary display
/// controller matched by class alone would have its BAR0 written through as if it
/// were a framebuffer, potentially clobbering unrelated physical resources.
fn find_display() -> Option<(u8, u8, u8)> {
    for slot in 0u8..32 {
        let id = pci_read32(0, slot, 0, 0x00);
        let vendor = (id & 0xFFFF) as u16;
        let device = (id >> 16) as u16;
        if vendor == 0xFFFF {
            continue;
        }
        if BGA_PCI_IDS.contains(&(vendor, device)) {
            return Some((0, slot, 0));
        }
    }
    None
}

/// Map the LFB physical region into kernel virtual memory (uncached MMIO) at
/// `phys_offset + phys`, extending the bootloader's physical-memory window.
fn map_lfb(phys: u64, bytes: u64) -> Option<u64> {
    let phys_off = crate::kernel::memory::get_phys_offset();
    if phys_off == 0 {
        return None;
    }
    let virt_base = phys_off + phys;
    let pages = ((bytes + 0xFFF) / 0x1000) as u64;
    // W^X: the LFB is device memory we only ever write pixels to — never execute.
    let flags = PageTableFlags::PRESENT
        | PageTableFlags::WRITABLE
        | PageTableFlags::NO_CACHE
        | PageTableFlags::NO_EXECUTE;

    use x86_64::structures::paging::mapper::MapToError;
    let res = crate::kernel::memory::with_runtime_mapper(|mapper, alloc| {
        for i in 0..pages {
            let page = Page::<Size4KiB>::containing_address(VirtAddr::new(virt_base + i * 0x1000));
            let frame = PhysFrame::<Size4KiB>::containing_address(PhysAddr::new(phys + i * 0x1000));
            unsafe {
                match mapper.map_to(page, frame, flags, alloc) {
                    Ok(f) => f.flush(),
                    // Already mapped to the SAME physical frame — the LFB overlaps the
                    // bootloader's offset window, so these pages are pre-mapped to
                    // exactly this frame. Benign no-op.
                    Err(MapToError::PageAlreadyMapped(existing)) if existing == frame => {}
                    // Covered by a 2 MiB huge page in the bootloader's offset window.
                    // That window is an identity-at-offset map, so the huge page maps
                    // exactly this physical address — the LFB is already reachable at
                    // `virt_base`. We can't override its cache/NX bits per-4K here, but
                    // the mapping is correct; treat as success (this is how the LFB was
                    // always reached). Distinct from a genuine error below.
                    Err(MapToError::ParentEntryHugePage) => {}
                    // Already mapped to a DIFFERENT frame ⇒ we'd draw through the wrong
                    // memory. A real error — abort.
                    Err(MapToError::PageAlreadyMapped(existing)) => {
                        crate::serial_println!(
                            "[fb] LFB page {:#x} already mapped to {:#x}, want {:#x} — abort",
                            page.start_address().as_u64(),
                            existing.start_address().as_u64(),
                            frame.start_address().as_u64()
                        );
                        return Err(crate::kernel::memory::MapError::MappingFailed);
                    }
                    // Out of frames for an intermediate table, etc. — abort.
                    Err(_) => {
                        crate::serial_println!(
                            "[fb] failed to map LFB page {:#x} — abort",
                            page.start_address().as_u64()
                        );
                        return Err(crate::kernel::memory::MapError::MappingFailed);
                    }
                }
            }
        }
        Ok(())
    });
    res.ok().map(|_| virt_base)
}

static FB_INIT_DONE: core::sync::atomic::AtomicBool = core::sync::atomic::AtomicBool::new(false);

/// Initialise the framebuffer: try virtio-gpu first (see the module docs), and
/// only fall back to programming the BGA/std-vga LFB if no virtio-gpu device
/// is present. Returns true on success. Idempotent: concurrent or repeated
/// calls after the first success are no-ops (re-programming the BGA /
/// re-mapping under live readers would be racy).
pub fn init() -> bool {
    if super::virtio_gpu::init() {
        crate::serial_println!("[fb] using the virtio-gpu backend");
        return true;
    }
    // Win the init race exactly once. If another caller already completed init,
    // report the live state instead of reprogramming the device.
    if FB_INIT_DONE
        .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
        .is_err()
    {
        return is_active();
    }
    // On failure, release the guard so a later call may retry from a clean slate.
    if init_inner() {
        crate::serial_println!("[fb] using the BGA/std-vga backend (no virtio-gpu device found)");
        true
    } else {
        FB_INIT_DONE.store(false, Ordering::Release);
        false
    }
}

fn init_inner() -> bool {
    let (bus, slot, func) = match find_display() {
        Some(loc) => loc,
        None => {
            crate::serial_println!("[fb] no PCI display device found");
            return false;
        }
    };

    // Confirm a real Bochs Graphics Adapter is behind this device before we program
    // any BGA register or trust BAR0 as a linear framebuffer.
    if !bga_present() {
        crate::serial_println!("[fb] device at slot {} is not a responding BGA — aborting", slot);
        return false;
    }

    // BAR0 holds the linear framebuffer base. Only a 32-bit, memory-space,
    // prefetchable BAR is valid as an LFB: bit0=0 means memory space; bits[2:1]=00
    // means 32-bit. Reject I/O BARs and 64-bit BARs (whose base spans BAR0+BAR1) —
    // misreading either would hand us a bogus physical base to map and write.
    let bar0 = pci_read32(bus, slot, func, 0x10);
    if bar0 & 0x1 != 0 {
        crate::serial_println!("[fb] BAR0 is an I/O BAR, not an LFB — aborting");
        return false;
    }
    if (bar0 >> 1) & 0x3 == 0x2 {
        crate::serial_println!("[fb] BAR0 is a 64-bit BAR (unsupported here) — aborting");
        return false;
    }
    let lfb_phys = (bar0 & 0xFFFF_FFF0) as u64;
    if lfb_phys == 0 {
        crate::serial_println!("[fb] display BAR0 is zero");
        return false;
    }

    let (w, h) = (DEFAULT_W, DEFAULT_H);
    let pitch = w * 4;
    let size = (pitch * h) as u64;

    // Adapter limits for the mode list: GETCAPS makes XRES/YRES read back the
    // maximum supported resolution; index 0x0A reports VRAM in 64 KiB units
    // (0 on very old BGA revisions → assume QEMU's default 16 MiB).
    bga_write(VBE_DISPI_INDEX_ENABLE, VBE_DISPI_GETCAPS);
    let max_w = bga_read(VBE_DISPI_INDEX_XRES) as u32;
    let max_h = bga_read(VBE_DISPI_INDEX_YRES) as u32;
    bga_write(VBE_DISPI_INDEX_ENABLE, 0);
    let vram_64k = bga_read(VBE_DISPI_INDEX_VIDEO_MEMORY_64K) as u64;
    let vram = if vram_64k == 0 { 16 * 1024 * 1024 } else { vram_64k * 64 * 1024 };
    BGA_MAX_W.store(if max_w >= w { max_w } else { 1600 }, Ordering::Relaxed);
    BGA_MAX_H.store(if max_h >= h { max_h } else { 1200 }, Ordering::Relaxed);
    BGA_VRAM.store(vram, Ordering::Relaxed);

    // Program the graphics mode.
    bga_write(VBE_DISPI_INDEX_ENABLE, 0);
    bga_write(VBE_DISPI_INDEX_XRES, w as u16);
    bga_write(VBE_DISPI_INDEX_YRES, h as u16);
    bga_write(VBE_DISPI_INDEX_BPP, 32);
    bga_write(VBE_DISPI_INDEX_ENABLE, VBE_DISPI_ENABLED | VBE_DISPI_LFB_ENABLED);

    let virt = match map_lfb(lfb_phys, size) {
        Some(v) => v,
        None => {
            crate::serial_println!("[fb] failed to map LFB at phys {:#x}", lfb_phys);
            return false;
        }
    };

    // Publish dimensions/pitch/phys BEFORE FB_VIRT. `is_active()` and every drawing
    // routine gate on FB_VIRT != 0, so it must be the LAST field stored — otherwise a
    // reader could observe a live pointer with width/height/pitch still zero and
    // compute a bogus offset. The SeqCst store of FB_VIRT releases the earlier ones.
    FB_PHYS.store(lfb_phys, Ordering::SeqCst);
    FB_WIDTH.store(w, Ordering::SeqCst);
    FB_HEIGHT.store(h, Ordering::SeqCst);
    FB_PITCH.store(pitch, Ordering::SeqCst);
    FB_VIRT.store(virt, Ordering::SeqCst);

    crate::serial_println!(
        "[fb] framebuffer {}x{}x32 @ phys {:#x} -> virt {:#x}",
        w, h, lfb_phys, virt
    );
    true
}

/// True once a graphics mode + LFB mapping is active (either backend).
pub fn is_active() -> bool {
    super::virtio_gpu::is_active() || FB_VIRT.load(Ordering::Relaxed) != 0
}

pub fn width() -> u32 {
    if super::virtio_gpu::is_active() {
        super::virtio_gpu::width()
    } else {
        FB_WIDTH.load(Ordering::Relaxed)
    }
}
pub fn height() -> u32 {
    if super::virtio_gpu::is_active() {
        super::virtio_gpu::height()
    } else {
        FB_HEIGHT.load(Ordering::Relaxed)
    }
}
pub fn pitch() -> u32 {
    if super::virtio_gpu::is_active() {
        super::virtio_gpu::pitch()
    } else {
        FB_PITCH.load(Ordering::Relaxed)
    }
}

/// Physical base address of the pixel backing store — for mapping the
/// framebuffer into a userspace compositor (see `sys_fb_map`), letting it
/// present with a direct memcpy instead of a copying syscall. Under virtio-gpu
/// this is ordinary cacheable RAM (not an MMIO LFB), so those writes are also
/// cheaper per-byte than the BGA path.
pub fn phys_base() -> u64 {
    if super::virtio_gpu::is_active() {
        super::virtio_gpu::phys_base()
    } else {
        FB_PHYS.load(Ordering::Relaxed)
    }
}

/// Framebuffer size in bytes (`pitch * height`).
pub fn size_bytes() -> u64 {
    if super::virtio_gpu::is_active() {
        super::virtio_gpu::size_bytes()
    } else {
        (pitch() as u64) * (height() as u64)
    }
}

/// Tell the active backend that the rect `(x, y, w, h)` just changed. Under
/// virtio-gpu this issues TRANSFER_TO_HOST_2D + RESOURCE_FLUSH for exactly that
/// rect (see `virtio_gpu::flush_rect`) — the explicit-damage primitive this
/// whole driver exists to provide. Under the BGA backend it's a no-op (the LFB
/// write is already visible to the host with no separate flush step), so
/// callers can unconditionally call this after every present without needing
/// to know which backend is live.
pub fn flush(x: u32, y: u32, w: u32, h: u32) -> bool {
    if super::virtio_gpu::is_active() {
        super::virtio_gpu::flush_rect(x, y, w, h)
    } else {
        true
    }
}

/// Blit a tightly-packed `bw`x`bh` buffer of 32-bit pixels to (x, y), clipped.
pub fn blit(x: u32, y: u32, bw: u32, bh: u32, pixels: &[u32]) {
    if super::virtio_gpu::is_active() {
        return super::virtio_gpu::blit(x, y, bw, bh, pixels);
    }
    let (w, h) = (width(), height());
    if bw == 0 || bh == 0 || x >= w || y >= h {
        return;
    }
    let p = match fb_ptr() {
        Some(p) => p,
        None => return,
    };
    let pitch = (FB_PITCH.load(Ordering::Relaxed) / 4) as usize;
    // Clip the visible window up front and iterate ONLY over on-screen pixels — no
    // looping across a large attacker-supplied bw/bh whose pixels are all clipped.
    // x < w and y < h, so these subtractions don't underflow.
    let vis_cols = core::cmp::min(bw, w - x) as usize;
    let vis_rows = core::cmp::min(bh, h - y) as usize;
    let bw = bw as usize;
    let (x, y) = (x as usize, y as usize);
    // All index arithmetic is in usize and bounded by screen dimensions, so the u32
    // additions/multiplications that could overflow are gone.
    for row in 0..vis_rows {
        let src_row = row * bw;
        let dst_row = (y + row) * pitch;
        for col in 0..vis_cols {
            let idx = src_row + col;
            if idx >= pixels.len() {
                break; // source row shorter than declared — stop this row
            }
            unsafe {
                *p.add(dst_row + x + col) = pixels[idx];
            }
        }
    }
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

/// Pack 0xRRGGBB into the framebuffer's pixel format.
#[inline]
pub fn rgb(r: u8, g: u8, b: u8) -> u32 {
    ((r as u32) << 16) | ((g as u32) << 8) | (b as u32)
}

/// Read a pixel back from the framebuffer (used for cursor save-under).
#[inline]
pub fn get_pixel(x: u32, y: u32) -> u32 {
    if super::virtio_gpu::is_active() {
        return super::virtio_gpu::get_pixel(x, y);
    }
    let (w, h) = (width(), height());
    if x >= w || y >= h {
        return 0;
    }
    if let Some(p) = fb_ptr() {
        let pitch = FB_PITCH.load(Ordering::Relaxed) / 4;
        unsafe { *p.add((y * pitch + x) as usize) }
    } else {
        0
    }
}

#[inline]
pub fn put_pixel(x: u32, y: u32, color: u32) {
    if super::virtio_gpu::is_active() {
        return super::virtio_gpu::put_pixel(x, y, color);
    }
    let (w, h) = (width(), height());
    if x >= w || y >= h {
        return;
    }
    if let Some(p) = fb_ptr() {
        let pitch = FB_PITCH.load(Ordering::Relaxed) / 4;
        unsafe {
            *p.add((y * pitch + x) as usize) = color;
        }
    }
}

/// Fill a rectangle (clipped to screen bounds).
pub fn fill_rect(x: u32, y: u32, rw: u32, rh: u32, color: u32) {
    if super::virtio_gpu::is_active() {
        return super::virtio_gpu::fill_rect(x, y, rw, rh, color);
    }
    let (w, h) = (width(), height());
    if fb_ptr().is_none() || x >= w || y >= h {
        return;
    }
    // saturating_add so a huge rw/rh can't wrap the upper bound below the start.
    let x1 = x.saturating_add(rw).min(w);
    let y1 = y.saturating_add(rh).min(h);
    let pitch = FB_PITCH.load(Ordering::Relaxed) / 4;
    let p = fb_ptr().unwrap();
    for yy in y..y1 {
        let row = (yy * pitch) as usize;
        for xx in x..x1 {
            unsafe {
                *p.add(row + xx as usize) = color;
            }
        }
    }
}

/// Fill the entire screen.
pub fn clear(color: u32) {
    if super::virtio_gpu::is_active() {
        return super::virtio_gpu::clear(color);
    }
    fill_rect(0, 0, width(), height(), color);
}

/// Draw a 1px rectangle outline.
pub fn stroke_rect(x: u32, y: u32, rw: u32, rh: u32, color: u32) {
    fill_rect(x, y, rw, 1, color);
    fill_rect(x, y + rh.saturating_sub(1), rw, 1, color);
    fill_rect(x, y, 1, rh, color);
    fill_rect(x + rw.saturating_sub(1), y, 1, rh, color);
}

/// Draw a demonstration desktop: a vertical-gradient background, a panel/taskbar,
/// and a couple of windows with title bars. Proves the framebuffer end-to-end.
pub fn draw_demo_desktop() {
    if !is_active() {
        return;
    }
    let (w, h) = (width(), height());

    // Vertical gradient background (deep blue → teal).
    for y in 0..h {
        let t = y * 255 / h.max(1);
        let color = rgb(16, (40 + t / 3) as u8, (90 + t / 4) as u8);
        fill_rect(0, y, w, 1, color);
    }

    // Top menu bar.
    fill_rect(0, 0, w, 28, rgb(28, 28, 36));
    fill_rect(0, 27, w, 1, rgb(70, 70, 90));

    // A window.
    draw_window(120, 90, 480, 320, rgb(40, 90, 200));
    // A second, overlapping window.
    draw_window(360, 240, 420, 300, rgb(60, 160, 90));

    // Bottom dock/taskbar.
    fill_rect(0, h - 44, w, 44, rgb(22, 22, 30));
    fill_rect(0, h - 44, w, 1, rgb(70, 70, 90));
    // Three dock icons.
    for i in 0..3u32 {
        fill_rect(16 + i * 52, h - 36, 36, 28, rgb(90, 90, 120));
        stroke_rect(16 + i * 52, h - 36, 36, 28, rgb(150, 150, 180));
    }
}

/// Draw a single window: shadow, body, title bar, and three control dots.
pub fn draw_window(x: u32, y: u32, ww: u32, wh: u32, accent: u32) {
    // Drop shadow.
    fill_rect(x + 6, y + 6, ww, wh, rgb(0, 0, 0));
    // Body.
    fill_rect(x, y, ww, wh, rgb(235, 235, 240));
    // Title bar.
    fill_rect(x, y, ww, 26, accent);
    // Window border.
    stroke_rect(x, y, ww, wh, rgb(20, 20, 30));
    // Traffic-light controls.
    fill_rect(x + 10, y + 9, 9, 9, rgb(230, 90, 80));
    fill_rect(x + 26, y + 9, 9, 9, rgb(235, 190, 70));
    fill_rect(x + 42, y + 9, 9, 9, rgb(110, 200, 110));
    // Content panel.
    fill_rect(x + 8, y + 34, ww - 16, wh - 42, rgb(255, 255, 255));
}

// ── Display modes ───────────────────────────────────────────────────────────

/// The modes the active backend can set, as `(width, height, flags)` with
/// `mikro_abi::DISPLAY_MODE_*` flags (exactly one is CURRENT). virtio-gpu
/// offers the host's preferred mode plus every standard mode that fits its
/// backing buffer; BGA offers the standard modes within its GETCAPS maximum
/// and VRAM.
pub fn modes() -> alloc::vec::Vec<(u32, u32, u32)> {
    use mikro_abi::{DISPLAY_MODE_CURRENT, DISPLAY_MODE_PREFERRED};
    let mut out: alloc::vec::Vec<(u32, u32, u32)> = alloc::vec::Vec::new();
    if !is_active() {
        return out;
    }
    let (cw, ch) = (width(), height());
    let (fits, pref): (alloc::boxed::Box<dyn Fn(u32, u32) -> bool>, Option<(u32, u32)>) =
        if super::virtio_gpu::is_active() {
            let cap = super::virtio_gpu::capacity_bytes();
            (alloc::boxed::Box::new(move |w: u32, h: u32| (w as u64) * (h as u64) * 4 <= cap), super::virtio_gpu::preferred_mode())
        } else {
            let (mw, mh, vram) = (BGA_MAX_W.load(Ordering::Relaxed), BGA_MAX_H.load(Ordering::Relaxed), BGA_VRAM.load(Ordering::Relaxed));
            (alloc::boxed::Box::new(move |w: u32, h: u32| w <= mw && h <= mh && (w as u64) * (h as u64) * 4 <= vram), None)
        };
    let mut push = |w: u32, h: u32, extra: u32| {
        if let Some(e) = out.iter_mut().find(|m| m.0 == w && m.1 == h) {
            e.2 |= extra;
            return;
        }
        if out.len() < mikro_abi::DISPLAY_MODES_MAX {
            out.push((w, h, extra));
        }
    };
    push(cw, ch, DISPLAY_MODE_CURRENT);
    if let Some((pw, ph)) = pref {
        if fits(pw, ph) {
            push(pw, ph, DISPLAY_MODE_PREFERRED);
        }
    }
    for &(w, h) in STANDARD_MODES.iter() {
        if fits(w, h) {
            push(w, h, 0);
        }
    }
    out.sort_by_key(|m| (m.0 as u64) * (m.1 as u64) * 10_000 + m.0 as u64);
    out
}

/// Switch the active backend to `w`×`h` (callers validate against `modes()`).
/// Returns true on success; on failure the previous mode stays active.
pub fn set_mode(w: u32, h: u32) -> bool {
    if super::virtio_gpu::is_active() {
        return super::virtio_gpu::set_mode(w, h);
    }
    let virt_old = FB_VIRT.load(Ordering::Relaxed);
    if virt_old == 0 {
        return false;
    }
    let _g = BGA_MODE_LOCK.lock();
    if w == width() && h == height() {
        return true;
    }
    let lfb_phys = FB_PHYS.load(Ordering::Relaxed);
    let pitch = w * 4;
    let size = (pitch as u64) * (h as u64);
    if size > BGA_VRAM.load(Ordering::Relaxed) {
        return false;
    }
    // Map the (possibly larger) LFB span before publishing the new geometry.
    let Some(virt) = map_lfb(lfb_phys, size) else {
        return false;
    };
    // Park readers (FB_VIRT == 0 ⇒ inactive) while the registers change.
    FB_VIRT.store(0, Ordering::SeqCst);
    bga_write(VBE_DISPI_INDEX_ENABLE, 0);
    bga_write(VBE_DISPI_INDEX_XRES, w as u16);
    bga_write(VBE_DISPI_INDEX_YRES, h as u16);
    bga_write(VBE_DISPI_INDEX_BPP, 32);
    bga_write(VBE_DISPI_INDEX_ENABLE, VBE_DISPI_ENABLED | VBE_DISPI_LFB_ENABLED);
    FB_WIDTH.store(w, Ordering::SeqCst);
    FB_HEIGHT.store(h, Ordering::SeqCst);
    FB_PITCH.store(pitch, Ordering::SeqCst);
    FB_VIRT.store(virt, Ordering::SeqCst);
    crate::serial_println!("[fb] BGA mode set to {}x{}x32", w, h);
    true
}
