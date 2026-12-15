//! xHCI (USB 3.x) host controller driver — single interrupter; polled, or
//! interrupt-driven where the platform delivers MSI-X/MSI/INTx (aarch64).
//!
//! Brings up the first PCI function with class 0C/03/30 (QEMU `qemu-xhci`,
//! most real controllers): maps BAR0, takes ownership from the BIOS, resets
//! the controller, then sets up the DCBAA, scratchpad buffers, the command
//! ring and a single-segment event ring on interrupter 0, and starts it with
//! interrupts disabled (USBCMD.INTE = 0, IMAN.IE = 0); on aarch64 `init`
//! then switches them on if `arm64::msi` attaches an interrupt (see
//! "Interrupt mode" below).
//!
//! At boot (`init`) every connected root-hub port is reset and its device
//! enumerated synchronously: Enable Slot, Address Device, GET_DESCRIPTOR
//! (device, configuration, HID report), Evaluate Context for a full-speed
//! EP0 max packet, Configure Endpoint, SET_CONFIGURATION. HID interfaces are
//! bound as:
//!   * boot keyboard (03/01/01): SET_PROTOCOL(boot) + SET_IDLE(0); reports are
//!     diffed into PS/2 set-1 scancodes (`usb::hid`) → `keyboard::usb_inject_*`,
//!   * boot mouse (03/01/02): SET_PROTOCOL(boot); relative → `mouse::usb_inject_relative`,
//!   * any other HID pointer with X/Y in its report descriptor (usb-tablet):
//!     report protocol, absolute coordinates scaled to the screen →
//!     `mouse::usb_inject_absolute`.
//!
//! After that the driver is polled from the timer tick or its interrupt (`poll`, BSP only, a
//! `try_lock` so it never spins): it drains the event ring (a cheap check of
//! one cycle bit when idle), turns completed interrupt-IN transfers into input
//! and re-queues them, and generates keyboard typematic repeat. Input is only
//! delivered when the consumers' locks are free; otherwise it waits a tick.
//!
//! USB Video Class cameras (interface class 0x0E, also inside IAD 0xEF/02/01
//! composite devices) are recognised during enumeration (`usb::uvc` /
//! `mikro_uvc` parse the VC/VS descriptors) and kept idle until a client
//! starts streaming (`camera_start`, process context): SET_INTERFACE(0),
//! VS probe/commit (26/34/48-byte block), Configure Endpoint for the
//! streaming endpoint, SET_INTERFACE(alt) for isochronous cameras, then a
//! ring of one-page TDs (Isoch TRBs with SIA, or Normal TRBs for bulk
//! cameras) that the poll path refills as they complete. Payloads are
//! assembled into frames by `mikro_uvc::Assembler` and published to the
//! triple-buffered frame store in `usb::uvc`. The poll path never touches the
//! heap. Only one camera (the first) is driven.
//!
//! Hot-plug (root-hub ports only — hubs are not supported): a port's connect
//! status change is noted by the poll path; a newly connected device is
//! enumerated (after a 100 ms debounce) from process context by
//! `service_hotplug`, which the `camera_*` syscalls call. A disconnect drops
//! the device's HID endpoints / camera at once and disables its slot later in
//! process context.
//!
//! Events that arrive while a synchronous command or control transfer is
//! waiting are dispatched (HID reports, camera payloads, port changes)
//! instead of dropped.
//!
//! Limitations: no hubs, no MSI/IRQ, isochronous payloads ≤ 4 KiB per service
//! interval (every high-speed alt setting; SuperSpeed ones above that are not
//! used), DMA pages are not freed on failed enumeration or unplug (there is no
//! `free_dma` yet; the camera's TD pages are allocated once and reused).

use core::sync::atomic::{AtomicBool, Ordering};
use spin::Mutex;
#[cfg(not(target_arch = "aarch64"))]
use x86_64::instructions::port::Port;
use x86_64::structures::paging::{Mapper, Page, PageTableFlags, PhysFrame, Size4KiB};
use x86_64::{PhysAddr, VirtAddr};

use crate::drivers::framework;
use crate::drivers::pci::{self, PciDevice};
use crate::drivers::usb::{self, hid, uvc, ConfigInfo, DeviceDescriptor};
use crate::kernel::memory;

// ── TRB types ───────────────────────────────────────────────────────────────
const TRB_NORMAL: u32 = 1;
const TRB_SETUP: u32 = 2;
const TRB_DATA: u32 = 3;
const TRB_STATUS: u32 = 4;
const TRB_ISOCH: u32 = 5;
const TRB_LINK: u32 = 6;
const TRB_ENABLE_SLOT: u32 = 9;
const TRB_DISABLE_SLOT: u32 = 10;
const TRB_ADDRESS_DEVICE: u32 = 11;
const TRB_CONFIGURE_EP: u32 = 12;
const TRB_EVALUATE_CTX: u32 = 13;
const TRB_RESET_EP: u32 = 14;
const TRB_STOP_EP: u32 = 15;
const TRB_SET_TR_DEQUEUE: u32 = 16;
const EV_TRANSFER: u32 = 32;
const EV_CMD_COMPLETE: u32 = 33;
const EV_PORT_STATUS: u32 = 34;

// TRB control bits.
const TRB_CYCLE: u32 = 1 << 0;
const TRB_TC: u32 = 1 << 1; // link: toggle cycle
const TRB_ISP: u32 = 1 << 2;
const TRB_IOC: u32 = 1 << 5;
const TRB_IDT: u32 = 1 << 6;
/// Isoch TRB: Start Isoch ASAP (ignore the Frame ID field).
const TRB_SIA: u32 = 1 << 31;

// Completion codes.
const CC_SUCCESS: u8 = 1;
const CC_STALL: u8 = 6;
const CC_SHORT_PACKET: u8 = 13;
const CC_RING_UNDERRUN: u8 = 14;
const CC_RING_OVERRUN: u8 = 15;
const CC_STOPPED: u8 = 26;
const CC_STOPPED_LEN_INVALID: u8 = 27;
const CC_STOPPED_SHORT: u8 = 28;

// Operational registers.
const OP_USBCMD: u64 = 0x00;
const OP_USBSTS: u64 = 0x04;
const OP_PAGESIZE: u64 = 0x08;
const OP_CRCR: u64 = 0x18;
const OP_DCBAAP: u64 = 0x30;
const OP_CONFIG: u64 = 0x38;
const OP_PORTSC: u64 = 0x400;

const CMD_RS: u32 = 1 << 0;
const CMD_HCRST: u32 = 1 << 1;
const STS_HCH: u32 = 1 << 0;
const STS_CNR: u32 = 1 << 11;

// PORTSC bits.
const PORT_CCS: u32 = 1 << 0;
const PORT_PED: u32 = 1 << 1;
const PORT_PR: u32 = 1 << 4;
const PORT_PP: u32 = 1 << 9;
const PORT_CSC: u32 = 1 << 17;
const PORT_PRC: u32 = 1 << 21;
const PORT_CHANGE_BITS: u32 = 0x00FE_0000; // CSC..CEC (RW1C)
/// Bits that keep their value when written back (everything else is RO,
/// RW1C or a write-to-trigger bit — notably PED, which a 1 would disable).
const PORT_PRESERVE: u32 = 0x0E00_C3E0;

/// TRBs per ring page (the last one is the Link TRB on producer rings).
const RING_TRBS: usize = 256;
/// Event ring size (TRBs): 4 pages, so a streaming camera (one event per
/// 125 µs service interval) can't overrun it between 10 ms polls. Falls back
/// to one page if 4 contiguous pages aren't available.
const EV_TRBS_MAX: usize = 1024;
/// Upper bound of HID endpoints we poll.
const MAX_HID_EPS: usize = 8;
/// TDs kept queued on a camera's streaming endpoint (one DMA page each); the
/// ring has RING_TRBS - 1 usable slots and must never be completely full.
const CAM_TDS: usize = RING_TRBS - 2;
/// Bulk camera TD size (one page; payloads span TDs).
const CAM_BULK_TD: u32 = 4096;
/// Debounce before enumerating a newly connected port (USB 2.0 §7.1.7.3).
const HOTPLUG_DEBOUNCE_TICKS: u64 = 10;

// ── Small helpers ───────────────────────────────────────────────────────────

#[inline]
unsafe fn r8(a: u64) -> u8 {
    crate::drivers::mmio::read(a as *const u8)
}
#[inline]
unsafe fn r16(a: u64) -> u16 {
    crate::drivers::mmio::read(a as *const u16)
}
#[inline]
unsafe fn r32(a: u64) -> u32 {
    crate::drivers::mmio::read(a as *const u32)
}
#[inline]
unsafe fn w32(a: u64, v: u32) {
    crate::drivers::mmio::write(a as *mut u32, v)
}
/// 64-bit register write as two dwords, low first (valid for every xHCI
/// 64-bit register, and what controllers without 64-bit MMIO need).
#[inline]
unsafe fn w64(a: u64, v: u64) {
    w32(a, v as u32);
    w32(a + 4, (v >> 32) as u32);
}

/// Crude busy-wait: one port-0x80 write is ~1 µs on real hardware.
fn delay_us(us: u32) {
    #[cfg(target_arch = "aarch64")]
    crate::arm64::cpu::delay_us(us as u64);
    #[cfg(not(target_arch = "aarch64"))]
    for _ in 0..us {
        unsafe { Port::<u8>::new(0x80).write(0) };
    }
}
fn delay_ms(ms: u32) {
    delay_us(ms.saturating_mul(1000));
}

/// Poll `cond` up to `ms` milliseconds (10 µs granularity).
fn wait_until(ms: u32, mut cond: impl FnMut() -> bool) -> bool {
    for _ in 0..ms.saturating_mul(100) {
        if cond() {
            return true;
        }
        delay_us(10);
    }
    cond()
}

/// Map MMIO registers uncached (same scheme as `virtio_gpu::map_mmio`).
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

/// One zeroed DMA page `(phys, virt)`, below 4 GiB when the HC lacks AC64.
fn dma_pages(pages: usize, dma32: bool) -> Option<(u64, u64)> {
    if dma32 {
        memory::alloc_dma32(pages)
    } else {
        memory::alloc_dma(pages)
    }
}

// ── Rings ───────────────────────────────────────────────────────────────────

/// A producer ring (command or transfer): one page, Link TRB in the last slot.
struct Ring {
    phys: u64,
    virt: u64,
    enq: usize,
    cycle: bool,
}

impl Ring {
    fn new(dma32: bool) -> Option<Ring> {
        let (phys, virt) = dma_pages(1, dma32)?;
        let link = virt + ((RING_TRBS - 1) * 16) as u64;
        unsafe {
            w64(link, phys);
            w32(link + 8, 0);
            w32(link + 12, (TRB_LINK << 10) | TRB_TC); // cycle 0: not yet owned by the HC
        }
        Some(Ring { phys, virt, enq: 0, cycle: true })
    }

    /// Enqueue one TRB (cycle bit supplied here). Returns its physical address.
    fn push(&mut self, param: u64, status: u32, control: u32) -> u64 {
        let at = self.virt + (self.enq * 16) as u64;
        let phys = self.phys + (self.enq * 16) as u64;
        let cyc = if self.cycle { TRB_CYCLE } else { 0 };
        unsafe {
            w64(at, param);
            w32(at + 8, status);
            core::sync::atomic::fence(Ordering::SeqCst);
            w32(at + 12, (control & !TRB_CYCLE) | cyc);
        }
        self.enq += 1;
        if self.enq == RING_TRBS - 1 {
            // Hand the Link TRB to the HC with the current cycle, then wrap.
            let link = self.virt + ((RING_TRBS - 1) * 16) as u64;
            unsafe { w32(link + 12, (TRB_LINK << 10) | TRB_TC | cyc) };
            self.enq = 0;
            self.cycle = !self.cycle;
        }
        core::sync::atomic::fence(Ordering::SeqCst);
        phys
    }

    /// Current enqueue pointer with the DCS bit (for Set TR Dequeue Pointer).
    fn dequeue_ptr(&self) -> u64 {
        (self.phys + (self.enq * 16) as u64) | self.cycle as u64
    }
}

#[inline]
fn trb_type(ev: &[u32; 4]) -> u32 {
    (ev[3] >> 10) & 0x3F
}
#[inline]
fn trb_param(ev: &[u32; 4]) -> u64 {
    ev[0] as u64 | (ev[1] as u64) << 32
}
#[inline]
fn trb_cc(ev: &[u32; 4]) -> u8 {
    (ev[2] >> 24) as u8
}
#[inline]
fn trb_slot(ev: &[u32; 4]) -> u8 {
    (ev[3] >> 24) as u8
}
#[inline]
fn trb_ep(ev: &[u32; 4]) -> u8 {
    ((ev[3] >> 16) & 0x1F) as u8
}

// ── Device / endpoint state ─────────────────────────────────────────────────

/// A device slot during enumeration.
struct Slot {
    id: u8,
    port: u8,
    speed: u8,
    ep0: Ring,
    mps0: u16,
    in_phys: u64,
    in_virt: u64,
    out_virt: u64,
}

#[derive(Clone, Copy)]
enum HidKind {
    Keyboard,
    Pointer(hid::PointerLayout),
}

/// A polled interrupt-IN endpoint bound to a HID class driver.
struct HidEp {
    slot: u8,
    dci: u8,
    ring: Ring,
    buf_phys: u64,
    buf_virt: u64,
    len: u16,
    kind: HidKind,
    kbd: hid::BootKeyboard,
    dead: bool,
}

#[derive(Clone, Copy)]
enum PtrEv {
    Rel { dx: i32, dy: i32, wheel: i32, buttons: u8 },
    Abs { x: i32, y: i32, wheel: i32, buttons: u8 },
}

const PTR_QUEUE: usize = 16;

/// A running camera stream (the poll path refills its TDs).
struct Stream {
    dci: u8,
    bulk: bool,
    /// Bytes per TD (the isoch ESIT payload, or `CAM_BULK_TD`).
    td_len: u32,
    ep: uvc::EpParams,
    /// dwMaxPayloadTransferSize from the commit (bulk payload framing).
    max_payload: u32,
    asm: uvc::Assembler,
    /// Back buffer the assembler fills (swapped with the frame store).
    back: alloc::vec::Vec<u8>,
    format: u32,
    width: u32,
    height: u32,
    /// TDs whose completion is pending.
    queued: usize,
    /// Transfer errors since start (bulk halts end the stream).
    errors: u32,
    /// The endpoint halted: `cam_tick` ends the stream.
    failed: bool,
    /// Ring slots holding a TD the controller hasn't reported yet.
    inflight: [bool; RING_TRBS],
    /// Ring slot of the oldest in-flight TD (completion order = ring order).
    oldest: usize,
}

/// A UVC camera that has been addressed and configured.
struct CameraDev {
    slot: Slot,
    vendor: u16,
    product: u16,
    name: [u8; 48],
    info: alloc::boxed::Box<uvc::UvcInfo>,
    /// The format/frame the driver negotiates (fixed per device).
    choice: Option<uvc::Choice>,
    state: u32,
    stream: Option<Stream>,
    /// Transfer ring of the streaming endpoint (reused across starts).
    ring: Option<(u8, Ring)>,
    /// Retired back buffer, freed in process context.
    spare: Option<alloc::vec::Vec<u8>>,
    /// Unplugged: torn down in process context.
    gone: bool,
}

/// How the sink hands completed frames to the frame store.
struct CamSink<'a> {
    back: &'a mut alloc::vec::Vec<u8>,
    format: u32,
    width: u32,
    height: u32,
}

impl uvc::Sink for CamSink<'_> {
    fn buffer(&mut self) -> &mut [u8] {
        &mut self.back[..]
    }
    fn complete(&mut self, len: usize) {
        let meta = uvc::FrameMeta {
            format: self.format,
            width: self.width,
            height: self.height,
            timestamp_ms: crate::kernel::interrupts::get_ticks().saturating_mul(10),
        };
        if !uvc::publish(self.back, len, meta) {
            uvc::note_dropped();
        }
    }
}

fn cam_format_code(f: uvc::PixelFormat) -> u32 {
    match f {
        uvc::PixelFormat::Mjpeg => mikro_abi::CAM_FMT_MJPEG,
        uvc::PixelFormat::Yuy2 => mikro_abi::CAM_FMT_YUY2,
        uvc::PixelFormat::Nv12 => mikro_abi::CAM_FMT_NV12,
    }
}

/// Why `camera_start` failed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CamError {
    /// No controller / no camera.
    NoDevice,
    /// Out of memory.
    NoMemory,
    /// The device refused or misbehaved.
    Device,
}

struct Xhci {
    op: u64,
    db: u64,
    ir0: u64,
    max_slots: u8,
    max_ports: u8,
    /// HCIVERSION (0x0096, 0x0100, 0x0110, …).
    hciver: u16,
    ctx_size: usize,
    dma32: bool,
    dcbaa_virt: u64,
    cmd: Ring,
    ev_phys: u64,
    ev_virt: u64,
    ev_idx: usize,
    ev_cycle: bool,
    /// Scratch page for control-transfer data stages.
    ctrl_phys: u64,
    ctrl_virt: u64,
    /// USB major revision per port (index = port number), from the
    /// Supported Protocol capabilities (0 = unknown).
    port_rev: [u8; 256],
    eps: [Option<HidEp>; MAX_HID_EPS],
    /// Event ring size in TRBs.
    ev_trbs: usize,
    /// Tick of the last `service` (for events dispatched while waiting).
    now: u64,
    /// Boot-time port scan finished (port changes after it are hot-plug).
    booted: bool,
    /// Slot id of the device enumerated on each root port (0 = none).
    port_slot: [u8; 256],
    /// Tick a connect was seen on a free port (0 = nothing pending).
    hotplug_since: [u64; 256],
    /// Slots of unplugged devices, disabled from process context.
    dead_slots: [u8; 8],
    camera: Option<alloc::boxed::Box<CameraDev>>,
    /// One DMA page per camera TD, allocated on the first start and reused.
    cam_pages: alloc::vec::Vec<(u64, u64)>,
    /// A camera endpoint got new TDs this service pass (ring its doorbell).
    cam_doorbell: bool,
    // Input produced by `service`, delivered by `poll` once consumers are free.
    keys: hid::ScanBuf,
    ptr: [Option<PtrEv>; PTR_QUEUE],
    nptr: usize,
}

static XHCI: Mutex<Option<Xhci>> = Mutex::new(None);
static ACTIVE: AtomicBool = AtomicBool::new(false);

// ── Interrupt mode (aarch64: MSI-X/MSI/INTx through the GIC) ────────────────
//
// With an interrupt, interrupter 0 runs with IMAN.IE + USBCMD.INTE: every
// event raises it and the handler (`on_irq`) acks it and runs `poll`. The
// timer tick then only services the controller when something is time-based
// (`tick`): a held key's typematic repeat, a streaming camera, an event the
// handler could not drain because the driver lock was held, plus a 4 Hz
// safety net (hot-plug debounce).

/// Interrupter 0 + operational registers for the handler's ack (0 = polled).
static IRQ_IR0: core::sync::atomic::AtomicU64 = core::sync::atomic::AtomicU64::new(0);
#[cfg(target_arch = "aarch64")]
static IRQ_OP: core::sync::atomic::AtomicU64 = core::sync::atomic::AtomicU64::new(0);
/// The handler found the driver busy; the next tick must drain.
static MISSED: AtomicBool = AtomicBool::new(false);
/// `service` has time-based work (key repeat, camera).
static WANTS_TICK: AtomicBool = AtomicBool::new(false);
#[cfg(target_arch = "aarch64")]
const IMAN_IP: u32 = 1 << 0;
#[cfg(target_arch = "aarch64")]
const IMAN_IE: u32 = 1 << 1;
#[cfg(target_arch = "aarch64")]
const CMD_INTE: u32 = 1 << 2;
#[cfg(target_arch = "aarch64")]
const STS_EINT: u32 = 1 << 3;

fn irq_mode() -> bool {
    IRQ_IR0.load(Ordering::Relaxed) != 0
}

/// Interrupter 0 fired: ack it (dropping INTx), then drain like the tick.
#[cfg(target_arch = "aarch64")]
fn on_irq() {
    let ir0 = IRQ_IR0.load(Ordering::Relaxed);
    let op = IRQ_OP.load(Ordering::Relaxed);
    if ir0 == 0 {
        return;
    }
    unsafe {
        w32(op + OP_USBSTS, STS_EINT);
        w32(ir0, IMAN_IE | IMAN_IP);
    }
    poll(crate::kernel::interrupts::get_ticks());
}

/// Switch interrupter 0 to interrupt mode if the platform can deliver one.
#[cfg(target_arch = "aarch64")]
fn enable_irq(d: &pci::PciDevice, x: &Xhci) {
    if crate::arm64::msi::attach(d, "xhci", true, on_irq).is_none() {
        return;
    }
    IRQ_OP.store(x.op, Ordering::Relaxed);
    IRQ_IR0.store(x.ir0, Ordering::Relaxed);
    unsafe {
        w32(x.ir0, IMAN_IE | IMAN_IP);
        w32(x.op + OP_USBCMD, r32(x.op + OP_USBCMD) | CMD_INTE);
    }
}

#[cfg(not(target_arch = "aarch64"))]
fn enable_irq(_d: &pci::PciDevice, _x: &Xhci) {}

/// Timer-tick hook: everything when polled; with an interrupt only the
/// time-based work (see above).
pub fn tick(now: u64) {
    if !irq_mode() || MISSED.swap(false, Ordering::AcqRel) || WANTS_TICK.load(Ordering::Relaxed) || now % 25 == 0 {
        poll(now);
    }
}
/// `HCIVERSION << 16 | max_ports << 8 | max_slots` of the running controller
/// (System Information; read without taking the driver lock).
static HC_SUMMARY: core::sync::atomic::AtomicU32 = core::sync::atomic::AtomicU32::new(0);
/// Read-only list of enumerated devices for `hw_usb` (one per root port).
const USB_LIST_MAX: usize = 16;
static USB_DEVS: Mutex<[Option<mikro_abi::HwUsbDev>; USB_LIST_MAX]> = Mutex::new([None; USB_LIST_MAX]);

// `usb_list_forget` runs from the timer tick (`service` → `detach_port`), so
// the other users take `USB_DEVS` with interrupts off (no self-deadlock).
fn usb_list_note(rec: mikro_abi::HwUsbDev) {
    x86_64::instructions::interrupts::without_interrupts(|| {
        let mut l = USB_DEVS.lock();
        let slot = l.iter().position(|e| matches!(e, Some(d) if d.port == rec.port)).or_else(|| l.iter().position(|e| e.is_none()));
        if let Some(i) = slot {
            l[i] = Some(rec);
        }
    });
}

fn usb_list_forget(port: u8) {
    for e in USB_DEVS.lock().iter_mut() {
        if matches!(e, Some(d) if d.port == port) {
            *e = None;
        }
    }
}

const NONE_EP: Option<HidEp> = None;

impl Xhci {
    // ── Register access ─────────────────────────────────────────────────────
    fn portsc_addr(&self, port: u8) -> u64 {
        self.op + OP_PORTSC + 0x10 * (port as u64 - 1)
    }
    fn ring_doorbell(&self, slot: u8, target: u8) {
        core::sync::atomic::fence(Ordering::SeqCst);
        unsafe { w32(self.db + 4 * slot as u64, target as u32) };
    }

    // ── Bring-up ────────────────────────────────────────────────────────────
    fn bring_up(d: &PciDevice) -> Result<Xhci, &'static str> {
        let bar = d.bars[0];
        if !bar.is_mmio() || bar.base == 0 {
            return Err("BAR0 is not an MMIO BAR");
        }
        let cmd = d.command();
        d.set_command(cmd | pci::CMD_MEM_SPACE | pci::CMD_BUS_MASTER | pci::CMD_INTX_DISABLE);
        let mmio = map_mmio(bar.base, bar.size.clamp(0x1000, 0x10_0000)).ok_or("cannot map BAR0")?;

        let (caplen, hciver, hcs1, hcs2, hcc1, dboff, rtsoff) = unsafe {
            (r8(mmio), r16(mmio + 2), r32(mmio + 4), r32(mmio + 8), r32(mmio + 0x10), r32(mmio + 0x14), r32(mmio + 0x18))
        };
        if caplen == 0 || hcs1 == 0xFFFF_FFFF {
            return Err("capability registers unreadable");
        }
        let op = mmio + caplen as u64;
        let max_slots = (hcs1 & 0xFF) as u8;
        let max_ports = (hcs1 >> 24) as u8;
        let ctx_size = if hcc1 & (1 << 2) != 0 { 64 } else { 32 };
        let dma32 = hcc1 & 1 == 0;
        let xecp = ((hcc1 >> 16) as u64) << 2;

        // BIOS → OS handoff (USB Legacy Support capability) and port protocols.
        let mut port_rev = [0u8; 256];
        if xecp != 0 {
            let mut p = mmio + xecp;
            for _ in 0..64 {
                let v = unsafe { r32(p) };
                match v & 0xFF {
                    1 => unsafe {
                        if v & (1 << 16) != 0 {
                            w32(p, v | (1 << 24));
                            if !wait_until(1000, || r32(p) & (1 << 16) == 0) {
                                crate::serial_println!("[xhci] BIOS did not release the controller; continuing");
                            }
                        }
                        // Disable legacy SMIs and clear their status.
                        let ctl = r32(p + 4);
                        w32(p + 4, (ctl & 0x000E_1FEE) | 0xE000_0000);
                    },
                    2 => {
                        let major = (v >> 24) as u8;
                        let d2 = unsafe { r32(p + 8) };
                        let first = (d2 & 0xFF) as usize;
                        let count = ((d2 >> 8) & 0xFF) as usize;
                        for port in first..(first + count).min(256) {
                            port_rev[port] = major;
                        }
                    }
                    _ => {}
                }
                let next = (v >> 8) & 0xFF;
                if next == 0 {
                    break;
                }
                p += (next as u64) << 2;
            }
        }

        // Stop, then reset.
        unsafe {
            if r32(op + OP_USBSTS) & STS_HCH == 0 {
                w32(op + OP_USBCMD, r32(op + OP_USBCMD) & !CMD_RS);
                if !wait_until(100, || r32(op + OP_USBSTS) & STS_HCH != 0) {
                    return Err("controller did not halt");
                }
            }
            w32(op + OP_USBCMD, CMD_HCRST);
            delay_ms(1);
            if !wait_until(1000, || r32(op + OP_USBCMD) & CMD_HCRST == 0 && r32(op + OP_USBSTS) & STS_CNR == 0) {
                return Err("controller reset timed out");
            }
            if r32(op + OP_PAGESIZE) & 1 == 0 {
                return Err("controller does not support 4 KiB pages");
            }
        }

        let slots_en = max_slots.min(32);
        unsafe { w32(op + OP_CONFIG, slots_en as u32) };

        // DCBAA (+ scratchpad array in entry 0).
        let (dcbaa_phys, dcbaa_virt) = dma_pages(1, dma32).ok_or("out of DMA memory")?;
        let n_scratch = (((hcs2 >> 21) & 0x1F) << 5) | ((hcs2 >> 27) & 0x1F);
        if n_scratch > 0 {
            let arr_pages = ((n_scratch as usize * 8) + 4095) / 4096;
            let (arr_phys, arr_virt) = dma_pages(arr_pages, dma32).ok_or("out of DMA memory")?;
            for i in 0..n_scratch as u64 {
                let (p, _) = dma_pages(1, dma32).ok_or("out of DMA memory")?;
                unsafe { crate::drivers::mmio::write((arr_virt + i * 8) as *mut u64, p) };
            }
            unsafe { crate::drivers::mmio::write(dcbaa_virt as *mut u64, arr_phys) };
        }
        unsafe { w64(op + OP_DCBAAP, dcbaa_phys) };

        // Command ring.
        let cmd_ring = Ring::new(dma32).ok_or("out of DMA memory")?;
        unsafe { w64(op + OP_CRCR, cmd_ring.phys | 1) };

        // Event ring: one segment of EV_TRBS_MAX entries (one page if that
        // much contiguous memory isn't available), ERST with one entry.
        // A segment must not cross a 64 KiB boundary (xHCI 6.5).
        let big = EV_TRBS_MAX * 16;
        let (ev_trbs, (ev_phys, ev_virt)) = match dma_pages(big / 4096, dma32) {
            Some(p) if (p.0 & 0xFFFF) as usize + big <= 0x1_0000 => (EV_TRBS_MAX, p),
            _ => (RING_TRBS, dma_pages(1, dma32).ok_or("out of DMA memory")?),
        };
        let (erst_phys, erst_virt) = dma_pages(1, dma32).ok_or("out of DMA memory")?;
        unsafe {
            crate::drivers::mmio::write(erst_virt as *mut u64, ev_phys);
            crate::drivers::mmio::write((erst_virt + 8) as *mut u32, ev_trbs as u32);
        }
        let rt = mmio + (rtsoff & !0x1F) as u64;
        let ir0 = rt + 0x20;
        unsafe {
            w32(ir0, 0); // IMAN: interrupts off (polled)
            w32(ir0 + 4, 0); // IMOD
            w32(ir0 + 8, 1); // ERSTSZ
            w64(ir0 + 0x18, ev_phys); // ERDP
            w64(ir0 + 0x10, erst_phys); // ERSTBA (last: latches the ERST)
        }

        let (ctrl_phys, ctrl_virt) = dma_pages(1, dma32).ok_or("out of DMA memory")?;

        // Run (USBCMD.INTE stays 0).
        unsafe {
            w32(op + OP_USBCMD, CMD_RS);
            if !wait_until(100, || r32(op + OP_USBSTS) & STS_HCH == 0) {
                return Err("controller did not start");
            }
        }

        crate::serial_println!(
            "[xhci] controller {:02x}:{:02x}.{} {:04x}:{:04x} v{:x}.{:02x}: {} slots, {} ports, {}-byte contexts, {} scratchpad(s){}",
            d.bus, d.dev, d.func, d.vendor, d.device, hciver >> 8, hciver & 0xFF,
            max_slots, max_ports, ctx_size, n_scratch, if dma32 { ", 32-bit DMA" } else { "" }
        );

        Ok(Xhci {
            op,
            db: mmio + (dboff & !0x3) as u64,
            ir0,
            max_slots: slots_en,
            max_ports,
            hciver,
            ctx_size,
            dma32,
            dcbaa_virt,
            cmd: cmd_ring,
            ev_phys,
            ev_virt,
            ev_idx: 0,
            ev_cycle: true,
            ctrl_phys,
            ctrl_virt,
            port_rev,
            eps: [NONE_EP; MAX_HID_EPS],
            ev_trbs,
            now: 0,
            booted: false,
            port_slot: [0; 256],
            hotplug_since: [0; 256],
            dead_slots: [0; 8],
            camera: None,
            cam_pages: alloc::vec::Vec::new(),
            cam_doorbell: false,
            keys: hid::ScanBuf::new(),
            ptr: [None; PTR_QUEUE],
            nptr: 0,
        })
    }

    // ── Event ring ──────────────────────────────────────────────────────────
    fn next_event(&mut self) -> Option<[u32; 4]> {
        let at = self.ev_virt + (self.ev_idx * 16) as u64;
        let ctl = unsafe { r32(at + 12) };
        if (ctl & 1 != 0) != self.ev_cycle {
            return None;
        }
        core::sync::atomic::fence(Ordering::SeqCst);
        let ev = unsafe { [r32(at), r32(at + 4), r32(at + 8), ctl] };
        self.ev_idx += 1;
        if self.ev_idx >= self.ev_trbs {
            self.ev_idx = 0;
            self.ev_cycle = !self.ev_cycle;
        }
        Some(ev)
    }

    /// Publish the dequeue pointer (and clear Event Handler Busy).
    fn ack_events(&self) {
        let p = self.ev_phys + (self.ev_idx * 16) as u64;
        unsafe { w64(self.ir0 + 0x18, p | (1 << 3)) };
    }

    /// Wait (synchronously) for an event matching `pred`. Other events are
    /// dispatched as `service` would (HID reports, camera payloads, port
    /// changes), so nothing is lost while a command or control transfer runs.
    fn wait_event(&mut self, ms: u32, pred: impl Fn(&[u32; 4]) -> bool) -> Option<[u32; 4]> {
        #[cfg(target_arch = "aarch64")]
        {
            // Sleep until the next event's interrupt instead of spinning.
            let mut found = None;
            crate::arm64::msi::wait(ms, irq_mode(), || {
                while let Some(ev) = self.next_event() {
                    self.ack_events();
                    if pred(&ev) {
                        found = Some(ev);
                        return true;
                    }
                    self.dispatch(&ev, self.now);
                }
                false
            });
            found
        }
        #[cfg(not(target_arch = "aarch64"))]
        {
            for _ in 0..ms.saturating_mul(100) {
                while let Some(ev) = self.next_event() {
                    self.ack_events();
                    if pred(&ev) {
                        return Some(ev);
                    }
                    self.dispatch(&ev, self.now);
                }
                delay_us(10);
            }
            None
        }
    }

    /// Handle one asynchronous event.
    fn dispatch(&mut self, ev: &[u32; 4], now: u64) {
        match trb_type(ev) {
            EV_TRANSFER => self.handle_transfer(ev, now),
            EV_PORT_STATUS => self.on_port_status((ev[0] >> 24) as u8, now),
            _ => {}
        }
    }

    /// Issue a command and wait for its completion. Returns (code, slot id).
    fn command(&mut self, param: u64, status: u32, control: u32) -> Option<(u8, u8)> {
        let trb = self.cmd.push(param, status, control);
        self.ring_doorbell(0, 0);
        let ev = self.wait_event(500, |e| trb_type(e) == EV_CMD_COMPLETE && trb_param(e) == trb)?;
        Some((trb_cc(&ev), trb_slot(&ev)))
    }

    // ── Contexts ────────────────────────────────────────────────────────────
    /// Input context entry `i` (0 = input control, 1 = slot, 1+dci = endpoint).
    fn in_ctx(&self, s: &Slot, i: usize) -> u64 {
        s.in_virt + (i * self.ctx_size) as u64
    }

    fn clear_input(&self, s: &Slot) {
        unsafe { core::ptr::write_bytes(s.in_virt as *mut u8, 0, 33 * self.ctx_size) };
    }

    fn write_ep0_ctx(&self, s: &Slot) {
        let ep = self.in_ctx(s, 2);
        unsafe {
            w32(ep, 0);
            w32(ep + 4, (3 << 1) | (4 << 3) | ((s.mps0 as u32) << 16)); // CErr=3, Control
            w64(ep + 8, s.ep0.phys | 1);
            w32(ep + 16, 8); // average TRB length
        }
    }

    // ── Control transfers on EP0 ────────────────────────────────────────────
    /// Run a control transfer using the scratch page for the data stage.
    /// Returns the number of bytes transferred, or the completion code.
    fn control(&mut self, s: &mut Slot, rt: u8, req: u8, value: u16, index: u16, len: u16) -> Result<usize, u8> {
        let len = len.min(4096);
        let dir_in = rt & 0x80 != 0;
        let setup = rt as u64 | (req as u64) << 8 | (value as u64) << 16 | (index as u64) << 32 | (len as u64) << 48;
        let trt = if len == 0 { 0 } else if dir_in { 3 } else { 2 };
        s.ep0.push(setup, 8, (TRB_SETUP << 10) | TRB_IDT | (trt << 16));
        if len > 0 {
            s.ep0.push(self.ctrl_phys, len as u32, (TRB_DATA << 10) | TRB_ISP | ((dir_in as u32) << 16));
        }
        let status_in = len == 0 || !dir_in;
        let status_trb = s.ep0.push(0, 0, (TRB_STATUS << 10) | TRB_IOC | ((status_in as u32) << 16));
        self.ring_doorbell(s.id, 1);

        let id = s.id;
        let mut residual = 0usize;
        loop {
            let Some(ev) = self.wait_event(500, |e| trb_type(e) == EV_TRANSFER && trb_slot(e) == id && trb_ep(e) == 1) else {
                return Err(0);
            };
            let cc = trb_cc(&ev);
            if cc == CC_SHORT_PACKET {
                residual = (ev[2] & 0xFF_FFFF) as usize;
                if trb_param(&ev) == status_trb {
                    break;
                }
                continue;
            }
            if cc != CC_SUCCESS {
                if cc == CC_STALL {
                    self.recover_ep(s.id, 1, s.ep0.dequeue_ptr());
                }
                return Err(cc);
            }
            if trb_param(&ev) == status_trb {
                break;
            }
        }
        Ok((len as usize).saturating_sub(residual))
    }

    /// Clear a halted endpoint and point it at `deq` (Reset EP + Set TR Dequeue).
    fn recover_ep(&mut self, slot: u8, dci: u8, deq: u64) {
        let target = ((slot as u32) << 24) | ((dci as u32) << 16);
        let _ = self.command(0, 0, (TRB_RESET_EP << 10) | target);
        let _ = self.command(deq, 0, (TRB_SET_TR_DEQUEUE << 10) | target);
    }

    fn ctrl_bytes(&self, n: usize) -> &[u8] {
        unsafe { core::slice::from_raw_parts(self.ctrl_virt as *const u8, n.min(4096)) }
    }

    // ── Ports ───────────────────────────────────────────────────────────────
    /// Reset a connected port that is not yet enabled. Returns PORTSC after.
    fn reset_port(&self, port: u8) -> u32 {
        let a = self.portsc_addr(port);
        unsafe {
            let sc = r32(a);
            if sc & PORT_PP == 0 {
                w32(a, (sc & PORT_PRESERVE) | PORT_PP);
                delay_ms(20);
            }
            let sc = r32(a);
            if sc & PORT_PED == 0 {
                w32(a, (sc & PORT_PRESERVE) | PORT_PR);
                wait_until(500, || r32(a) & PORT_PRC != 0 && r32(a) & PORT_PR == 0);
                delay_ms(10); // reset recovery
            }
            // Clear every change bit (RW1C).
            let sc = r32(a);
            w32(a, (sc & PORT_PRESERVE) | (sc & PORT_CHANGE_BITS));
            r32(a)
        }
    }

    fn scan_ports(&mut self) -> usize {
        let mut bound = 0;
        for port in 1..=self.max_ports {
            let sc = unsafe { r32(self.portsc_addr(port)) };
            if sc & PORT_CCS == 0 {
                continue;
            }
            let sc = self.reset_port(port);
            let rev = self.port_rev[port as usize];
            if sc & PORT_PED == 0 {
                crate::serial_println!("[xhci] port {}: device present but port did not enable (PORTSC={:#x})", port, sc);
                continue;
            }
            let speed = ((sc >> 10) & 0xF) as u8;
            crate::serial_println!(
                "[xhci] port {}: connected, USB{} port, {} speed",
                port, if rev == 0 { 2 } else { rev }, speed_name(speed)
            );
            match self.enumerate(port, speed) {
                Ok(n) => bound += n,
                Err(e) => crate::serial_println!("[xhci] port {}: enumeration failed: {}", port, e),
            }
        }
        bound
    }

    // ── Enumeration ─────────────────────────────────────────────────────────
    /// Address and configure the device on `port`; bind its HID interfaces.
    /// Returns the number of HID endpoints bound.
    fn enumerate(&mut self, port: u8, speed: u8) -> Result<usize, &'static str> {
        let (cc, slot_id) = self.command(0, 0, TRB_ENABLE_SLOT << 10).ok_or("Enable Slot timed out")?;
        if cc != CC_SUCCESS || slot_id == 0 || slot_id > self.max_slots {
            return Err("Enable Slot failed");
        }
        match self.enumerate_slot(port, speed, slot_id) {
            Ok(n) => {
                self.port_slot[port as usize] = slot_id;
                Ok(n)
            }
            Err(e) => {
                // Give the slot back so a retry (hot-plug) can start over.
                self.disable_slot(slot_id);
                Err(e)
            }
        }
    }

    /// Disable Slot + clear its DCBAA entry (any HID endpoints on it dropped).
    fn disable_slot(&mut self, slot_id: u8) {
        for e in self.eps.iter_mut() {
            if matches!(e, Some(h) if h.slot == slot_id) {
                *e = None;
            }
        }
        let _ = self.command(0, 0, (TRB_DISABLE_SLOT << 10) | ((slot_id as u32) << 24));
        unsafe { crate::drivers::mmio::write((self.dcbaa_virt + 8 * slot_id as u64) as *mut u64, 0) };
    }

    fn enumerate_slot(&mut self, port: u8, speed: u8, slot_id: u8) -> Result<usize, &'static str> {
        let (out_phys, out_virt) = dma_pages(1, self.dma32).ok_or("out of DMA memory")?;
        let (in_phys, in_virt) = dma_pages(1, self.dma32).ok_or("out of DMA memory")?;
        let ep0 = Ring::new(self.dma32).ok_or("out of DMA memory")?;
        unsafe { crate::drivers::mmio::write((self.dcbaa_virt + 8 * slot_id as u64) as *mut u64, out_phys) };

        let mps0: u16 = match speed {
            1 | 2 => 8, // full / low speed: start at 8, fixed up after the first read
            3 => 64,
            _ => 512,
        };
        let mut s = Slot { id: slot_id, port, speed, ep0, mps0, in_phys, in_virt, out_virt };

        // Address Device.
        self.clear_input(&s);
        unsafe {
            w32(self.in_ctx(&s, 0) + 4, 0b11); // add slot + EP0
            let sc = self.in_ctx(&s, 1);
            w32(sc, ((speed as u32) << 20) | (1 << 27));
            w32(sc + 4, (port as u32) << 16);
        }
        self.write_ep0_ctx(&s);
        match self.command(s.in_phys, 0, (TRB_ADDRESS_DEVICE << 10) | ((slot_id as u32) << 24)) {
            Some((CC_SUCCESS, _)) => {}
            Some((cc, _)) => {
                crate::serial_println!("[xhci] port {}: Address Device completion code {}", port, cc);
                return Err("Address Device failed");
            }
            None => return Err("Address Device timed out"),
        }

        // First 8 bytes of the device descriptor → real EP0 max packet size.
        self.control(&mut s, usb::RT_DEV_IN, usb::REQ_GET_DESCRIPTOR, (usb::DESC_DEVICE as u16) << 8, 0, 8)
            .map_err(|_| "GET_DESCRIPTOR(device, 8) failed")?;
        let real_mps = self.ctrl_bytes(8)[7] as u16;
        if speed <= 2 && matches!(real_mps, 8 | 16 | 32 | 64) && real_mps != s.mps0 {
            s.mps0 = real_mps;
            self.clear_input(&s);
            unsafe { w32(self.in_ctx(&s, 0) + 4, 0b10) };
            self.write_ep0_ctx(&s);
            if self.command(s.in_phys, 0, (TRB_EVALUATE_CTX << 10) | ((slot_id as u32) << 24)).map(|r| r.0) != Some(CC_SUCCESS) {
                return Err("Evaluate Context failed");
            }
        }

        let n = self.control(&mut s, usb::RT_DEV_IN, usb::REQ_GET_DESCRIPTOR, (usb::DESC_DEVICE as u16) << 8, 0, 18)
            .map_err(|_| "GET_DESCRIPTOR(device) failed")?;
        let dd = DeviceDescriptor::parse(self.ctrl_bytes(n)).ok_or("bad device descriptor")?;

        // Configuration descriptor: header first, then the whole tree.
        self.control(&mut s, usb::RT_DEV_IN, usb::REQ_GET_DESCRIPTOR, (usb::DESC_CONFIGURATION as u16) << 8, 0, 9)
            .map_err(|_| "GET_DESCRIPTOR(config) failed")?;
        let total = {
            let b = self.ctrl_bytes(9);
            u16::from_le_bytes([b[2], b[3]]).clamp(9, 4096)
        };
        let n = self.control(&mut s, usb::RT_DEV_IN, usb::REQ_GET_DESCRIPTOR, (usb::DESC_CONFIGURATION as u16) << 8, 0, total)
            .map_err(|_| "GET_DESCRIPTOR(config, full) failed")?;
        let cfg = ConfigInfo::parse(self.ctrl_bytes(n)).ok_or("bad configuration descriptor")?;
        // A video function? Parse its class-specific descriptors now, before
        // later control transfers reuse the scratch page.
        let mut uvc_info: Option<alloc::boxed::Box<uvc::UvcInfo>> = None;
        if cfg.interfaces[..cfg.num_interfaces].iter().any(|i| i.class == usb::CLASS_VIDEO) {
            let mut info = alloc::boxed::Box::new(uvc::UvcInfo::EMPTY);
            if info.parse_into(self.ctrl_bytes(n)) {
                uvc_info = Some(info);
            } else {
                crate::serial_println!("[xhci] port {}: video device without a usable UVC format/endpoint; not bound", port);
            }
        }

        crate::serial_println!(
            "[xhci] port {}: slot {} device {:04x}:{:04x} USB {:x}.{:02x} class {:02x} mps0 {} — {} interface(s)",
            port, slot_id, dd.vendor, dd.product, dd.usb_version >> 8, dd.usb_version & 0xFF,
            dd.class, s.mps0, cfg.num_interfaces
        );

        // Pick HID interfaces with an interrupt-IN endpoint.
        let mut picks: [Option<(usize, usb::EndpointInfo)>; 4] = [None; 4];
        let mut npicks = 0;
        for (i, itf) in cfg.interfaces[..cfg.num_interfaces].iter().enumerate() {
            crate::serial_println!(
                "[xhci] port {}:   interface {} class {:02x}/{:02x}/{:02x}",
                port, itf.number, itf.class, itf.subclass, itf.protocol
            );
            if itf.class != usb::CLASS_HID || npicks >= picks.len() {
                continue;
            }
            if let Some(ep) = itf.interrupt_in() {
                picks[npicks] = Some((i, ep));
                npicks += 1;
            }
        }

        // Configure Endpoint for every picked endpoint, then SET_CONFIGURATION.
        if npicks > 0 {
            self.clear_input(&s);
            let mut add = 1u32;
            let mut max_dci = 1u8;
            for &(_, ep) in picks[..npicks].iter().flatten() {
                add |= 1 << ep.dci();
                max_dci = max_dci.max(ep.dci());
            }
            unsafe {
                w32(self.in_ctx(&s, 0) + 4, add);
                // Slot context: copy the output one, update Context Entries.
                let src = s.out_virt;
                let dst = self.in_ctx(&s, 1);
                for k in 0..(self.ctx_size as u64 / 4) {
                    w32(dst + 4 * k, r32(src + 4 * k));
                }
                let d0 = r32(dst);
                w32(dst, (d0 & !(0x1F << 27)) | ((max_dci as u32) << 27));
                w32(dst + 12, 0);
            }
        }
        let mut rings: [Option<(Ring, u64, u64)>; 4] = [None, None, None, None];
        for (k, &(_, ep)) in picks[..npicks].iter().flatten().enumerate() {
            let ring = Ring::new(self.dma32).ok_or("out of DMA memory")?;
            let (bp, bv) = dma_pages(1, self.dma32).ok_or("out of DMA memory")?;
            let mps = (ep.max_packet & 0x7FF) as u32;
            let burst = if speed >= 3 { ((ep.max_packet >> 11) & 0x3) as u32 } else { 0 };
            let interval = if speed >= 3 {
                (ep.interval.clamp(1, 16) - 1) as u32
            } else {
                // Frames (1 ms) → 125 µs exponent: floor(log2(bInterval * 8)).
                let v = (ep.interval.max(1) as u32) * 8;
                (31 - v.leading_zeros()).clamp(3, 10)
            };
            let esit = mps * (burst + 1);
            let c = self.in_ctx(&s, 1 + ep.dci() as usize);
            unsafe {
                w32(c, interval << 16);
                w32(c + 4, (3 << 1) | (7 << 3) | (burst << 8) | (mps << 16)); // CErr=3, Interrupt IN
                w64(c + 8, ring.phys | 1);
                w32(c + 16, mps.max(1) | (esit << 16));
            }
            rings[k] = Some((ring, bp, bv));
        }
        if npicks > 0 {
            match self.command(s.in_phys, 0, (TRB_CONFIGURE_EP << 10) | ((slot_id as u32) << 24)) {
                Some((CC_SUCCESS, _)) => {}
                Some((cc, _)) => {
                    crate::serial_println!("[xhci] port {}: Configure Endpoint completion code {}", port, cc);
                    return Err("Configure Endpoint failed");
                }
                None => return Err("Configure Endpoint timed out"),
            }
        }
        self.control(&mut s, usb::RT_DEV_OUT, usb::REQ_SET_CONFIGURATION, cfg.value as u16, 0, 0)
            .map_err(|_| "SET_CONFIGURATION failed")?;

        // Bind the class drivers.
        let mut bound = 0;
        let mut drv: &str = "";
        for (k, &(ii, ep)) in picks[..npicks].iter().flatten().enumerate() {
            let itf = cfg.interfaces[ii];
            let ifn = itf.number as u16;
            let kind = if itf.subclass == hid::SUBCLASS_BOOT && itf.protocol == hid::PROTOCOL_KEYBOARD {
                let _ = self.control(&mut s, usb::RT_CLASS_IFACE_OUT, hid::REQ_SET_PROTOCOL, 0, ifn, 0);
                let _ = self.control(&mut s, usb::RT_CLASS_IFACE_OUT, hid::REQ_SET_IDLE, 0, ifn, 0);
                HidKind::Keyboard
            } else if itf.subclass == hid::SUBCLASS_BOOT && itf.protocol == hid::PROTOCOL_MOUSE {
                let _ = self.control(&mut s, usb::RT_CLASS_IFACE_OUT, hid::REQ_SET_PROTOCOL, 0, ifn, 0);
                let _ = self.control(&mut s, usb::RT_CLASS_IFACE_OUT, hid::REQ_SET_IDLE, 0, ifn, 0);
                HidKind::Pointer(hid::PointerLayout::boot_mouse())
            } else if itf.hid_report_len > 0 {
                let _ = self.control(&mut s, usb::RT_CLASS_IFACE_OUT, hid::REQ_SET_IDLE, 0, ifn, 0);
                let want = itf.hid_report_len.min(4096);
                match self.control(&mut s, usb::RT_IFACE_IN, usb::REQ_GET_DESCRIPTOR, (hid::DESC_HID_REPORT as u16) << 8, ifn, want) {
                    Ok(n) => match hid::PointerLayout::parse(self.ctrl_bytes(n)) {
                        Some(l) => HidKind::Pointer(l),
                        None => {
                            crate::serial_println!("[xhci] port {}:   interface {}: HID report has no X/Y; not bound", port, ifn);
                            continue;
                        }
                    },
                    Err(cc) => {
                        crate::serial_println!("[xhci] port {}:   interface {}: report descriptor read failed (cc {})", port, ifn, cc);
                        continue;
                    }
                }
            } else {
                continue;
            };

            let Some((ring, bp, bv)) = rings[k].take() else { continue };
            let Some(free) = self.eps.iter().position(|e| e.is_none()) else {
                crate::serial_println!("[xhci] too many HID endpoints; ignoring the rest");
                break;
            };
            let len = (ep.max_packet & 0x7FF).clamp(1, 64);
            let mut hep = HidEp {
                slot: slot_id,
                dci: ep.dci(),
                ring,
                buf_phys: bp,
                buf_virt: bv,
                len,
                kind,
                kbd: hid::BootKeyboard::new(),
                dead: false,
            };
            hep.ring.push(hep.buf_phys, len as u32, (TRB_NORMAL << 10) | TRB_IOC | TRB_ISP);
            self.ring_doorbell(slot_id, hep.dci);

            let (label, fw_name) = match kind {
                HidKind::Keyboard => ("USB keyboard (boot protocol)", "usbkbd"),
                HidKind::Pointer(l) if l.is_absolute() => ("USB tablet (absolute pointer, report protocol)", "usbtablet"),
                HidKind::Pointer(_) => ("USB mouse (relative pointer)", "usbmouse"),
            };
            crate::serial_println!(
                "[xhci] port {}: {} {:04x}:{:04x} iface {} ep {:#04x} mps {} interval {}",
                port, label, dd.vendor, dd.product, ifn, ep.address, len, ep.interval
            );
            if drv.is_empty() {
                drv = fw_name;
            }
            let name = alloc::format!("{}{}", fw_name, free);
            let dev_id = framework::DeviceId {
                bus: framework::BusType::Usb,
                vendor: dd.vendor as u32,
                device: dd.product as u32,
                subvendor: 0,
                subdevice: 0,
                class: ((itf.class as u32) << 16) | ((itf.subclass as u32) << 8) | itf.protocol as u32,
            };
            framework::add_device_with_class(&name, dev_id, framework::DeviceClass::Input, 0, 0);
            self.eps[free] = Some(hep);
            bound += 1;
        }
        // Summary for System Information (`hw_usb`).
        {
            let mut rec = mikro_abi::HwUsbDev::zeroed();
            rec.port = port;
            rec.speed = speed;
            let first = cfg.interfaces[..cfg.num_interfaces].first();
            let (c, sc, pr) = if dd.class == 0 { first.map_or((0, 0, 0), |i| (i.class, i.subclass, i.protocol)) } else { (dd.class, dd.subclass, dd.protocol) };
            rec.class = c;
            rec.subclass = sc;
            rec.protocol = pr;
            rec.num_interfaces = cfg.num_interfaces as u8;
            rec.vendor = dd.vendor;
            rec.product = dd.product;
            rec.usb_version = dd.usb_version;
            let drv = if uvc_info.is_some() { "uvc" } else { drv };
            let dn = drv.len().min(rec.driver.len() - 1);
            rec.driver[..dn].copy_from_slice(&drv.as_bytes()[..dn]);
            for (idx, out) in [(dd.manufacturer_str, 0usize), (dd.product_str, 1)] {
                if idx == 0 {
                    continue;
                }
                let v = ((usb::DESC_STRING as u16) << 8) | idx as u16;
                if let Ok(n) = self.control(&mut s, usb::RT_DEV_IN, usb::REQ_GET_DESCRIPTOR, v, usb::LANG_EN_US, 255) {
                    let mut tmp = [0u8; 32];
                    usb::string_descriptor_ascii(self.ctrl_bytes(n), &mut tmp[..31]);
                    if out == 0 { rec.manufacturer = tmp } else { rec.product_name = tmp }
                }
            }
            usb_list_note(rec);
        }
        if let Some(info) = uvc_info {
            self.bind_camera(s, &dd, info);
        }
        Ok(bound)
    }

    /// Keep a configured UVC device as the system camera (the first one only).
    fn bind_camera(&mut self, mut s: Slot, dd: &DeviceDescriptor, info: alloc::boxed::Box<uvc::UvcInfo>) {
        if self.camera.is_some() {
            crate::serial_println!("[xhci] port {}: another USB camera is already bound; ignoring this one", s.port);
            return;
        }
        let mut name = [0u8; 48];
        if dd.product_str != 0 {
            let idx = ((usb::DESC_STRING as u16) << 8) | dd.product_str as u16;
            if let Ok(n) = self.control(&mut s, usb::RT_DEV_IN, usb::REQ_GET_DESCRIPTOR, idx, usb::LANG_EN_US, 255) {
                usb::string_descriptor_ascii(self.ctrl_bytes(n), &mut name);
            }
        }
        if name[0] == 0 {
            name[..10].copy_from_slice(b"USB Camera");
        }
        let choice = uvc::choose(&info, 640, 480);
        let nlen = name.iter().position(|&c| c == 0).unwrap_or(name.len());
        crate::serial_println!(
            "[xhci] port {}: USB camera \"{}\" {:04x}:{:04x} UVC {:x}.{:02x}, VC iface {}, VS iface {}, {} format(s), {}",
            s.port, core::str::from_utf8(&name[..nlen]).unwrap_or("?"), dd.vendor, dd.product,
            info.uvc_version >> 8, info.uvc_version & 0xFF, info.vc_interface, info.vs_interface, info.usable_formats(),
            if info.bulk.is_some() { "bulk streaming" } else { "isochronous streaming" }
        );
        for f in &info.formats[..info.n_formats] {
            for fr in &f.frames[..f.n_frames] {
                crate::serial_println!(
                    "[xhci]   format {} {:?} frame {} {}x{} default interval {}",
                    f.index, f.kind, fr.index, fr.width, fr.height, fr.default_interval
                );
            }
        }
        for a in &info.alts[..info.n_alts] {
            crate::serial_println!(
                "[xhci]   alt {} ep {:#04x} {} bytes/interval",
                a.alt, a.ep_addr, a.bandwidth(uvc::Speed::from_xhci(s.speed))
            );
        }
        match choice {
            Some(c) => crate::serial_println!(
                "[xhci]   will stream {:?} {}x{} interval {} ({} byte frames)",
                c.format, c.width, c.height, c.interval, c.max_frame_bytes
            ),
            None => crate::serial_println!("[xhci]   no frame size fits the driver's limits; camera not usable"),
        }
        let dev_id = framework::DeviceId {
            bus: framework::BusType::Usb,
            vendor: dd.vendor as u32,
            device: dd.product as u32,
            subvendor: 0,
            subdevice: 0,
            class: ((usb::CLASS_VIDEO as u32) << 16) | ((uvc::SC_VIDEOCONTROL as u32) << 8),
        };
        framework::add_device_with_class("usbcam0", dev_id, framework::DeviceClass::Unknown, 0, 0);
        self.camera = Some(alloc::boxed::Box::new(CameraDev {
            slot: s,
            vendor: dd.vendor,
            product: dd.product,
            name,
            info,
            choice,
            state: mikro_abi::CAM_STATE_IDLE,
            stream: None,
            ring: None,
            spare: None,
            gone: false,
        }));
    }

    // ── Runtime servicing (timer tick) ──────────────────────────────────────
    fn push_ptr(&mut self, ev: PtrEv) {
        if self.nptr < PTR_QUEUE {
            self.ptr[self.nptr] = Some(ev);
            self.nptr += 1;
        } else {
            // Full: overwrite the newest so the latest state always wins.
            self.ptr[PTR_QUEUE - 1] = Some(ev);
        }
    }

    fn handle_transfer(&mut self, ev: &[u32; 4], now: u64) {
        let (slot, dci) = (trb_slot(ev), trb_ep(ev));
        let Some(i) = self.eps.iter().position(|e| matches!(e, Some(h) if h.slot == slot && h.dci == dci)) else {
            self.cam_transfer(ev);
            return;
        };
        let cc = trb_cc(ev);
        let mut rep = [0u8; 64];
        let (kind, n) = {
            let h = self.eps[i].as_mut().unwrap();
            if cc != CC_SUCCESS && cc != CC_SHORT_PACKET {
                if !h.dead {
                    crate::serial_println!("[xhci] slot {} ep {}: transfer error (cc {}); endpoint disabled", slot, dci, cc);
                }
                h.dead = true;
                return;
            }
            let n = (h.len as usize).saturating_sub((ev[2] & 0xFF_FFFF) as usize).min(64);
            unsafe { core::ptr::copy_nonoverlapping(h.buf_virt as *const u8, rep.as_mut_ptr(), n) };
            // Re-arm the endpoint before translating (the buffer is copied).
            h.ring.push(h.buf_phys, h.len as u32, (TRB_NORMAL << 10) | TRB_IOC | TRB_ISP);
            (h.kind, n)
        };
        self.ring_doorbell(slot, dci);

        match kind {
            HidKind::Keyboard => {
                let Xhci { eps, keys, .. } = self;
                if let Some(h) = eps[i].as_mut() {
                    h.kbd.on_report(&rep[..n], now, keys);
                }
            }
            HidKind::Pointer(layout) => {
                let Some(r) = layout.decode(&rep[..n]) else { return };
                if layout.is_absolute() {
                    let (Some(fx), Some(fy)) = (layout.x, layout.y) else { return };
                    let w = crate::drivers::framebuffer::width() as i64;
                    let hgt = crate::drivers::framebuffer::height() as i64;
                    let scale = |v: i32, f: hid::Field, size: i64| -> i32 {
                        let span = (f.logical_max as i64 - f.logical_min as i64).max(1);
                        (((v as i64 - f.logical_min as i64) * (size - 1).max(0)) / span) as i32
                    };
                    self.push_ptr(PtrEv::Abs { x: scale(r.x, fx, w), y: scale(r.y, fy, hgt), wheel: r.wheel, buttons: r.buttons });
                } else {
                    self.push_ptr(PtrEv::Rel { dx: r.x, dy: r.y, wheel: r.wheel, buttons: r.buttons });
                }
            }
        }
    }

    /// Drain pending events (bounded by the ring size) and run key repeat.
    fn service(&mut self, now: u64) {
        self.now = now;
        let mut n = 0;
        while n < self.ev_trbs {
            let Some(ev) = self.next_event() else { break };
            n += 1;
            self.dispatch(&ev, now);
            // Publish progress now and then so a long drain can't fill the ring.
            if n % 64 == 0 {
                self.ack_events();
            }
        }
        if n > 0 {
            self.ack_events();
        }
        self.cam_tick(now);
        let mut repeating = false;
        let Xhci { eps, keys, .. } = self;
        for h in eps.iter_mut().flatten() {
            if matches!(h.kind, HidKind::Keyboard) && !h.dead {
                h.kbd.on_tick(now, keys);
                repeating |= h.kbd.repeating();
            }
        }
        let streaming = self.camera.as_ref().map_or(false, |c| c.stream.is_some());
        WANTS_TICK.store(repeating || streaming || self.cam_doorbell, Ordering::Relaxed);
    }
}


// ── Hot-plug + UVC camera ───────────────────────────────────────────────────

/// Queue one TD at the ring's enqueue slot, using that slot's DMA page.
fn cam_push_td(ring: &mut Ring, pages: &[(u64, u64)], st: &mut Stream, hciver: u16) -> bool {
    let at = ring.enq;
    let Some(&(phys, _)) = pages.get(at) else { return false };
    if at >= RING_TRBS - 1 || st.inflight[at] {
        return false; // ring full (never overwrite a pending TD)
    }
    st.inflight[at] = true;
    st.queued += 1;
    if st.bulk {
        ring.push(phys, st.td_len, (TRB_NORMAL << 10) | TRB_IOC | TRB_ISP);
    } else {
        // TBC / TLBPC (xHCI 4.11.2.3); 0.96 controllers predate them, and
        // for USB 2 endpoints TBC is 0 with every packet in one "burst".
        let (tbc, tlbpc) = if hciver < 0x100 {
            (0, 0)
        } else {
            uvc::iso_td_counts(st.td_len, st.ep.max_packet, st.ep.max_burst)
        };
        ring.push(
            phys,
            st.td_len,
            (TRB_ISOCH << 10) | TRB_IOC | TRB_ISP | ((tbc & 3) << 7) | ((tlbpc & 0xF) << 16) | TRB_SIA,
        );
    }
    true
}

impl Xhci {
    // ── Port changes (poll path: no heap) ───────────────────────────────────
    fn on_port_status(&mut self, port: u8, now: u64) {
        if port < 1 || port > self.max_ports {
            return;
        }
        let a = self.portsc_addr(port);
        let sc = unsafe { r32(a) };
        unsafe { w32(a, (sc & PORT_PRESERVE) | (sc & PORT_CHANGE_BITS)) };
        if sc & PORT_CSC == 0 {
            // Reset / enable changes caused by our own port resets.
            return;
        }
        let p = port as usize;
        if sc & PORT_CCS == 0 {
            self.hotplug_since[p] = 0;
            if self.port_slot[p] != 0 {
                crate::serial_println!("[xhci] port {}: device disconnected", port);
                self.detach_port(port);
            }
        } else if self.port_slot[p] == 0 || sc & PORT_PED == 0 {
            // A new device (or a different one swapped in between polls).
            if self.port_slot[p] != 0 {
                self.detach_port(port);
            }
            if self.booted {
                self.hotplug_since[p] = now.max(1);
                crate::serial_println!("[xhci] port {}: device connected; enumerating on the next hot-plug service", port);
            }
        }
    }

    /// Forget the device on `port` (HID endpoints, camera); its slot is
    /// disabled later from process context.
    fn detach_port(&mut self, port: u8) {
        let slot = self.port_slot[port as usize];
        self.port_slot[port as usize] = 0;
        usb_list_forget(port);
        if slot == 0 {
            return;
        }
        for e in self.eps.iter_mut() {
            if matches!(e, Some(h) if h.slot == slot) {
                *e = None;
            }
        }
        if let Some(cam) = self.camera.as_mut() {
            if cam.slot.id == slot {
                cam.gone = true;
                if let Some(mut st) = cam.stream.take() {
                    uvc::store_halt();
                    cam.spare = Some(core::mem::take(&mut st.back));
                }
                cam.state = mikro_abi::CAM_STATE_IDLE;
                uvc::clear_owner();
                crate::serial_println!("[xhci] USB camera unplugged");
            }
        }
        if let Some(d) = self.dead_slots.iter_mut().find(|d| **d == 0) {
            *d = slot;
        }
    }

    /// Process context: retire unplugged devices, free retired camera
    /// buffers, enumerate debounced new connections.
    fn service_hotplug(&mut self) {
        let now = crate::kernel::interrupts::get_ticks();
        for i in 0..self.dead_slots.len() {
            let s = self.dead_slots[i];
            if s != 0 {
                self.dead_slots[i] = 0;
                self.disable_slot(s);
            }
        }
        if self.camera.as_ref().map_or(false, |c| c.gone) {
            self.camera = None;
        }
        if let Some(c) = self.camera.as_mut() {
            if c.stream.is_none() {
                c.spare = None;
            }
        }
        uvc::store_release();
        for port in 1..=self.max_ports {
            let p = port as usize;
            let since = self.hotplug_since[p];
            if since == 0 || now.saturating_sub(since) < HOTPLUG_DEBOUNCE_TICKS {
                continue;
            }
            self.hotplug_since[p] = 0;
            let sc = unsafe { r32(self.portsc_addr(port)) };
            if sc & PORT_CCS == 0 || self.port_slot[p] != 0 {
                continue;
            }
            let sc = self.reset_port(port);
            if sc & PORT_PED == 0 {
                crate::serial_println!("[xhci] port {}: hot-plugged device did not enable (PORTSC={:#x})", port, sc);
                continue;
            }
            let speed = ((sc >> 10) & 0xF) as u8;
            crate::serial_println!("[xhci] port {}: hot-plugged device, {} speed", port, speed_name(speed));
            match self.enumerate(port, speed) {
                Ok(n) => crate::serial_println!("[xhci] port {}: hot-plug enumeration done ({} HID endpoint(s))", port, n),
                Err(e) => crate::serial_println!("[xhci] port {}: hot-plug enumeration failed: {}", port, e),
            }
        }
    }

    // ── Camera streaming ────────────────────────────────────────────────────
    fn control_out(&mut self, s: &mut Slot, rt: u8, req: u8, value: u16, index: u16, data: &[u8]) -> Result<usize, u8> {
        let n = data.len().min(4096);
        unsafe { core::ptr::copy_nonoverlapping(data.as_ptr(), self.ctrl_virt as *mut u8, n) };
        self.control(s, rt, req, value, index, n as u16)
    }

    /// Configure Endpoint: add the streaming endpoint (`add`) or drop it.
    fn cam_configure_ep(&mut self, s: &Slot, dci: u8, add: Option<(uvc::EpParams, bool, u64, u32)>) -> bool {
        self.clear_input(s);
        unsafe {
            let ctl = self.in_ctx(s, 0);
            if add.is_some() {
                w32(ctl + 4, 1 | (1 << dci));
            } else {
                w32(ctl, 1 << dci);
                w32(ctl + 4, 1);
            }
            let src = s.out_virt;
            let dst = self.in_ctx(s, 1);
            for k in 0..(self.ctx_size as u64 / 4) {
                w32(dst + 4 * k, r32(src + 4 * k));
            }
            let d0 = r32(dst);
            let cur = (d0 >> 27) & 0x1F;
            let entries = if add.is_some() { cur.max(dci as u32) } else { cur }.max(1);
            w32(dst, (d0 & !(0x1F << 27)) | (entries << 27));
            w32(dst + 12, 0);
            if let Some((ep, bulk, deq, td_len)) = add {
                let c = self.in_ctx(s, 1 + dci as usize);
                // Isoch IN = 5 (CErr must be 0), Bulk IN = 6 (CErr 3).
                let (ty, cerr) = if bulk { (6u32, 3u32) } else { (5, 0) };
                w32(c, (ep.mult << 8) | (ep.interval << 16) | ((ep.esit >> 16) << 24));
                w32(c + 4, (cerr << 1) | (ty << 3) | (ep.max_burst << 8) | (ep.max_packet << 16));
                w64(c + 8, deq);
                w32(c + 16, td_len.min(0xFFFF) | ((ep.esit & 0xFFFF) << 16));
            }
        }
        match self.command(s.in_phys, 0, (TRB_CONFIGURE_EP << 10) | ((s.id as u32) << 24)) {
            Some((CC_SUCCESS, _)) => true,
            Some((cc, _)) => {
                crate::serial_println!("[xhci] camera: Configure Endpoint ({}) completion code {}", if add.is_some() { "add" } else { "drop" }, cc);
                false
            }
            None => false,
        }
    }

    /// A transfer event on a camera endpoint (poll path: no heap).
    fn cam_transfer(&mut self, ev: &[u32; 4]) {
        let (slot, dci) = (trb_slot(ev), trb_ep(ev));
        let hciver = self.hciver;
        let Xhci { camera, cam_pages, cam_doorbell, .. } = self;
        let Some(cam) = camera.as_mut() else { return };
        if cam.gone || cam.slot.id != slot {
            return;
        }
        let Some(st) = cam.stream.as_mut() else { return };
        let Some((rdci, ring)) = cam.ring.as_mut() else { return };
        if st.dci != dci || *rdci != dci {
            return;
        }
        let cc = trb_cc(ev);
        if cc == CC_RING_UNDERRUN || cc == CC_RING_OVERRUN {
            // Not tied to a TD: the endpoint ran dry; new TDs + a doorbell restart it.
            *cam_doorbell = true;
            return;
        }
        let ptr = trb_param(ev);
        let span = ((RING_TRBS - 1) * 16) as u64;
        if ptr < ring.phys || ptr >= ring.phys + span || (ptr - ring.phys) % 16 != 0 {
            return;
        }
        let idx = ((ptr - ring.phys) / 16) as usize;
        let Some(&(_, virt)) = cam_pages.get(idx) else { return };
        if !st.inflight[idx] {
            return; // stale or duplicate event
        }
        // TDs older than this one that never got an event were skipped by the
        // controller (Missed Service): count them lost and recycle them.
        let slots = RING_TRBS - 1;
        let mut lost = 0usize;
        let mut k = st.oldest % slots;
        while k != idx && lost < slots {
            if st.inflight[k] {
                st.inflight[k] = false;
                st.queued = st.queued.saturating_sub(1);
                lost += 1;
            }
            k = (k + 1) % slots;
        }
        if lost > 0 {
            st.asm.mark_error();
        }
        st.inflight[idx] = false;
        st.queued = st.queued.saturating_sub(1);
        st.oldest = (idx + 1) % slots;
        match cc {
            CC_SUCCESS | CC_SHORT_PACKET => {
                let residual = (ev[2] & 0xFF_FFFF) as usize;
                let n = (st.td_len as usize).saturating_sub(residual).min(4096);
                // SAFETY: `virt` is the identity-mapped DMA page of this TD,
                // which the controller has finished writing.
                let data = unsafe { core::slice::from_raw_parts(virt as *const u8, n) };
                let mut sink = CamSink { back: &mut st.back, format: st.format, width: st.width, height: st.height };
                if st.bulk {
                    st.asm.push_bulk(data, st.td_len as usize, st.max_payload as usize, &mut sink);
                } else {
                    st.asm.push_payload(data, &mut sink);
                }
            }
            CC_STOPPED | CC_STOPPED_LEN_INVALID | CC_STOPPED_SHORT => {
                // Stop Endpoint in progress: don't refill.
                return;
            }
            _ => {
                st.errors = st.errors.saturating_add(1);
                st.asm.mark_error();
                if st.bulk {
                    // Bulk errors halt the endpoint; end the stream.
                    if !st.failed {
                        crate::serial_println!("[xhci] camera: bulk transfer error (cc {}); stopping", cc);
                    }
                    st.failed = true;
                    return;
                }
                // Isochronous: a lost (micro)frame; the frame in progress is dropped.
            }
        }
        // Refill: one new TD per completed or lost one.
        for _ in 0..=lost {
            if !cam_push_td(ring, cam_pages, st, hciver) {
                break;
            }
            *cam_doorbell = true;
        }
    }

    /// End of a service pass: ring the camera's doorbell, end failed or
    /// abandoned streams.
    fn cam_tick(&mut self, now: u64) {
        let Some((slot, dci, failed)) =
            self.camera.as_ref().and_then(|c| c.stream.as_ref().map(|st| (c.slot.id, st.dci, st.failed)))
        else {
            self.cam_doorbell = false;
            return;
        };
        if self.cam_doorbell {
            self.cam_doorbell = false;
            self.ring_doorbell(slot, dci);
        }
        let idle = now.saturating_sub(uvc::last_seen()) > uvc::CLIENT_TIMEOUT_TICKS;
        if failed {
            self.cam_stop_hw(mikro_abi::CAM_STATE_ERROR);
        } else if idle {
            crate::serial_println!("[xhci] camera: client stopped fetching frames; stopping the stream");
            self.cam_stop_hw(mikro_abi::CAM_STATE_IDLE);
        }
    }

    /// Stop streaming (any context — no heap use): SET_INTERFACE(0) for
    /// isochronous cameras, Stop Endpoint, drop the endpoint. The back buffer
    /// is parked in `spare` and freed later in process context.
    fn cam_stop_hw(&mut self, new_state: u32) {
        let Some(mut cam) = self.camera.take() else { return };
        if let Some(mut st) = cam.stream.take() {
            uvc::store_halt();
            cam.spare = Some(core::mem::take(&mut st.back));
            if !cam.gone {
                let vs = cam.info.vs_interface as u16;
                if !st.bulk {
                    let _ = self.control(&mut cam.slot, uvc::RT_STD_IFACE_OUT, uvc::REQ_SET_INTERFACE, 0, vs, 0);
                }
                let target = ((cam.slot.id as u32) << 24) | ((st.dci as u32) << 16);
                let _ = self.command(0, 0, (TRB_STOP_EP << 10) | target);
                let _ = self.cam_configure_ep(&cam.slot, st.dci, None);
            }
            crate::serial_println!(
                "[xhci] camera: stream stopped ({} frames, {} dropped, {} transfer errors)",
                st.asm.frames_ok, st.asm.frames_dropped, st.errors
            );
        }
        cam.state = new_state;
        uvc::clear_owner();
        self.camera = Some(cam);
    }

    /// Process context: negotiate and start streaming.
    fn cam_start(&mut self) -> Result<(), CamError> {
        let Some(mut cam) = self.camera.take() else { return Err(CamError::NoDevice) };
        if cam.gone {
            self.camera = Some(cam);
            return Err(CamError::NoDevice);
        }
        if cam.stream.is_some() {
            self.camera = Some(cam);
            return Ok(());
        }
        cam.spare = None;
        let r = self.cam_start_inner(&mut cam);
        cam.state = if r.is_ok() { mikro_abi::CAM_STATE_STREAMING } else { mikro_abi::CAM_STATE_ERROR };
        self.camera = Some(cam);
        if r.is_err() {
            uvc::store_halt();
            uvc::store_release();
        }
        r
    }

    fn cam_start_inner(&mut self, cam: &mut CameraDev) -> Result<(), CamError> {
        let choice = cam.choice.ok_or(CamError::Device)?;
        let vs = cam.info.vs_interface as u16;
        let speed = uvc::Speed::from_xhci(cam.slot.speed);
        // Start from the zero-bandwidth alternate setting.
        let _ = self.control(&mut cam.slot, uvc::RT_STD_IFACE_OUT, uvc::REQ_SET_INTERFACE, 0, vs, 0);

        // Probe: SET_CUR our request, GET_CUR what the device agreed to.
        let mut plen = uvc::probe_len(cam.info.uvc_version);
        let req = uvc::Probe::request(&choice);
        let mut blk = [0u8; 48];
        let got = loop {
            blk.fill(0);
            req.encode(&mut blk[..plen]);
            let probe = (uvc::VS_PROBE_CONTROL as u16) << 8;
            match self.control_out(&mut cam.slot, uvc::RT_CLASS_IFACE_OUT, uvc::SET_CUR, probe, vs, &blk[..plen]) {
                Ok(_) => {}
                // Some "1.1" devices only take the 1.0 block.
                Err(_) if plen > 26 => {
                    plen = 26;
                    continue;
                }
                Err(cc) => {
                    crate::serial_println!("[xhci] camera: SET_CUR(PROBE) failed (cc {})", cc);
                    return Err(CamError::Device);
                }
            }
            let n = match self.control(&mut cam.slot, uvc::RT_CLASS_IFACE_IN, uvc::GET_CUR, probe, vs, plen as u16) {
                Ok(n) => n.min(plen),
                Err(cc) => {
                    crate::serial_println!("[xhci] camera: GET_CUR(PROBE) failed (cc {})", cc);
                    return Err(CamError::Device);
                }
            };
            blk[..n].copy_from_slice(&self.ctrl_bytes(n)[..n]);
            break uvc::Probe::decode(&blk[..n.max(26)]).ok_or(CamError::Device)?;
        };
        // The device may have adjusted the frame: use what it agreed to.
        let Some((fmt, fr)) = cam.info.frame(got.format_index, got.frame_index) else {
            crate::serial_println!("[xhci] camera: device answered unknown format {} frame {}", got.format_index, got.frame_index);
            return Err(CamError::Device);
        };
        let kind = fmt.kind.ok_or(CamError::Device)?;
        let (w, h) = (fr.width as u32, fr.height as u32);
        let cap = match kind.frame_bytes(w, h) {
            Some(n) => n,
            None => {
                let est = (w as usize) * (h as usize) * 2;
                let dev = got.max_frame_size as usize;
                if dev >= 1024 { dev.max(est) } else { est }.min(uvc::MAX_FRAME_BYTES)
            }
        };
        if cap == 0 || cap > uvc::MAX_FRAME_BYTES {
            crate::serial_println!("[xhci] camera: {}x{} frames are too large to buffer", w, h);
            return Err(CamError::Device);
        }
        // Commit exactly what the device returned.
        let commit = (uvc::VS_COMMIT_CONTROL as u16) << 8;
        if let Err(cc) = self.control_out(&mut cam.slot, uvc::RT_CLASS_IFACE_OUT, uvc::SET_CUR, commit, vs, &blk[..plen]) {
            crate::serial_println!("[xhci] camera: SET_CUR(COMMIT) failed (cc {})", cc);
            return Err(CamError::Device);
        }

        // Endpoint: the smallest isoch alt carrying the payload, or bulk.
        let (alt, bulk) = if cam.info.n_alts > 0 {
            let need = if got.max_payload == 0 { u32::MAX } else { got.max_payload };
            match uvc::pick_alt(&cam.info, speed, need, uvc::MAX_ISO_ESIT) {
                Some(a) => (a, false),
                None => {
                    crate::serial_println!("[xhci] camera: no isochronous alt setting within {} bytes/interval", uvc::MAX_ISO_ESIT);
                    return Err(CamError::Device);
                }
            }
        } else {
            (cam.info.bulk.ok_or(CamError::Device)?, true)
        };
        let ep = alt.ep_params(speed);
        let td_len = if bulk { CAM_BULK_TD } else { ep.esit.clamp(1, uvc::MAX_ISO_ESIT) };
        let dci = (alt.ep_addr & 0x0F) * 2 + 1;
        if dci < 3 {
            return Err(CamError::Device);
        }

        // DMA pages (one per ring slot) and the transfer ring.
        while self.cam_pages.len() < RING_TRBS - 1 {
            match dma_pages(1, self.dma32) {
                Some(p) => self.cam_pages.push(p),
                None => return Err(CamError::NoMemory),
            }
        }
        let ring = match cam.ring.take() {
            Some((d, r)) if d == dci => r,
            _ => Ring::new(self.dma32).ok_or(CamError::NoMemory)?,
        };
        let deq = ring.dequeue_ptr();
        cam.ring = Some((dci, ring));
        let back = uvc::store_begin(cap).ok_or(CamError::NoMemory)?;

        if !self.cam_configure_ep(&cam.slot, dci, Some((ep, bulk, deq, td_len))) {
            return Err(CamError::Device);
        }
        if !bulk {
            if let Err(cc) = self.control(&mut cam.slot, uvc::RT_STD_IFACE_OUT, uvc::REQ_SET_INTERFACE, alt.alt as u16, vs, 0) {
                crate::serial_println!("[xhci] camera: SET_INTERFACE({}) failed (cc {})", alt.alt, cc);
                let _ = self.cam_configure_ep(&cam.slot, dci, None);
                return Err(CamError::Device);
            }
        }
        let mut st = Stream {
            dci,
            bulk,
            td_len,
            ep,
            max_payload: got.max_payload,
            asm: uvc::Assembler::new(kind, w, h),
            back,
            format: cam_format_code(kind),
            width: w,
            height: h,
            queued: 0,
            errors: 0,
            failed: false,
            inflight: [false; RING_TRBS],
            oldest: 0,
        };
        if let Some((_, ring)) = cam.ring.as_mut() {
            st.oldest = ring.enq;
            for _ in 0..CAM_TDS {
                if !cam_push_td(ring, &self.cam_pages, &mut st, self.hciver) {
                    break;
                }
            }
        }
        cam.stream = Some(st);
        self.ring_doorbell(cam.slot.id, dci);
        crate::serial_println!(
            "[xhci] camera: streaming {:?} {}x{} interval {} — {} alt {} ep {:#04x}, {} bytes/TD, max payload {}, frame buffer {} bytes",
            kind, w, h, got.interval, if bulk { "bulk" } else { "isoch" }, alt.alt, alt.ep_addr, td_len, got.max_payload, cap
        );
        Ok(())
    }
}

fn speed_name(speed: u8) -> &'static str {
    match speed {
        1 => "full",
        2 => "low",
        3 => "high",
        4 => "super",
        5 => "super+",
        _ => "unknown",
    }
}

// ── Public API ──────────────────────────────────────────────────────────────

/// Probe and start the first xHCI controller and enumerate its root-hub
/// ports. Harmless (one log line) when no controller is present.
pub fn init() {
    pci::init();
    let ctrls = pci::find_all_class(0x0C, 0x03, Some(0x30));
    let Some(d) = ctrls.first().copied() else {
        crate::serial_println!("[xhci] no xHCI controller found");
        return;
    };
    if ctrls.len() > 1 {
        crate::serial_println!("[xhci] {} controllers present; driving only the first", ctrls.len());
    }
    let mut x = match Xhci::bring_up(&d) {
        Ok(x) => x,
        Err(e) => {
            crate::serial_println!("[xhci] controller init failed: {}", e);
            // Leave it quiescent: no bus mastering for a half-initialised HC.
            d.set_command(d.command() & !pci::CMD_BUS_MASTER);
            return;
        }
    };
    framework::add_device_with_class(
        "xhci0",
        framework::DeviceId {
            bus: framework::BusType::Pci,
            vendor: d.vendor as u32,
            device: d.device as u32,
            subvendor: 0,
            subdevice: 0,
            class: d.class_code(),
        },
        framework::DeviceClass::System,
        0,
        d.irq_line,
    );
    enable_irq(&d, &x);
    // Give freshly reset ports a moment to report their connections.
    delay_ms(20);
    let bound = x.scan_ports();
    x.booted = true;
    crate::serial_println!(
        "[xhci] ready: {} HID endpoint(s) bound{}; {}",
        bound,
        if x.camera.is_some() { ", 1 USB camera" } else { "" },
        if irq_mode() { "interrupt-driven" } else { "polling from the timer tick" }
    );
    HC_SUMMARY.store(((x.hciver as u32) << 16) | ((x.max_ports as u32) << 8) | x.max_slots as u32, Ordering::Relaxed);
    *XHCI.lock() = Some(x);
    ACTIVE.store(true, Ordering::Release);
}

/// Timer-tick hook (100 Hz). Cheap when idle: one cycle-bit read. Never
/// blocks: skips the tick if the driver or an input consumer is busy.
pub fn poll(now: u64) {
    if !ACTIVE.load(Ordering::Acquire) || crate::kernel::smp::cpu_index() != 0 {
        return;
    }
    let mut keys = [0u8; 192];
    let mut nkeys = 0;
    let mut ptr: [Option<PtrEv>; PTR_QUEUE] = [None; PTR_QUEUE];
    let mut nptr = 0;
    {
        let Some(mut guard) = XHCI.try_lock() else {
            MISSED.store(true, Ordering::Release);
            return;
        };
        let Some(x) = guard.as_mut() else { return };
        x.service(now);
        if x.keys.len > 0 && crate::drivers::keyboard::usb_inject_ready() {
            nkeys = x.keys.len;
            keys[..nkeys].copy_from_slice(x.keys.as_slice());
            x.keys.clear();
        }
        if x.nptr > 0 && crate::drivers::mouse::usb_inject_ready() {
            nptr = x.nptr;
            ptr = x.ptr;
            x.ptr = [None; PTR_QUEUE];
            x.nptr = 0;
        }
    }
    if nkeys > 0 {
        crate::drivers::keyboard::usb_inject_scancodes(&keys[..nkeys]);
    }
    for ev in ptr[..nptr].iter().flatten() {
        match *ev {
            PtrEv::Rel { dx, dy, wheel, buttons } => crate::drivers::mouse::usb_inject_relative(dx, dy, wheel, buttons),
            PtrEv::Abs { x, y, wheel, buttons } => crate::drivers::mouse::usb_inject_absolute(x, y, wheel, buttons),
        }
    }
}

/// True once a controller is running.
pub fn is_active() -> bool {
    ACTIVE.load(Ordering::Relaxed)
}

/// `(HCIVERSION, root ports, device slots)` of the running controller.
pub fn controller_summary() -> Option<(u16, u8, u8)> {
    let v = HC_SUMMARY.load(Ordering::Relaxed);
    if !is_active() || v == 0 {
        return None;
    }
    Some(((v >> 16) as u16, (v >> 8) as u8, v as u8))
}

/// Snapshot of the enumerated USB devices (read-only; `hw_usb`).
pub fn usb_devices() -> alloc::vec::Vec<mikro_abi::HwUsbDev> {
    let snap = x86_64::instructions::interrupts::without_interrupts(|| *USB_DEVS.lock());
    snap.iter().flatten().copied().collect()
}

// ── Camera / hot-plug API (process context: the `camera_*` syscalls) ────────

/// Enumerate debounced hot-plugged devices and retire unplugged ones.
pub fn service_hotplug() {
    if !ACTIVE.load(Ordering::Acquire) {
        return;
    }
    let mut g = XHCI.lock();
    if let Some(x) = g.as_mut() {
        x.service_hotplug();
    }
}

/// The attached camera, if any (also services hot-plug first).
pub fn camera_info() -> mikro_abi::CameraInfo {
    let mut out = mikro_abi::CameraInfo::zeroed();
    if !ACTIVE.load(Ordering::Acquire) {
        return out;
    }
    let mut g = XHCI.lock();
    let Some(x) = g.as_mut() else { return out };
    x.service_hotplug();
    let Some(c) = x.camera.as_ref().filter(|c| !c.gone) else { return out };
    out.present = 1;
    out.state = c.state;
    out.vendor = c.vendor;
    out.product = c.product;
    out.name = c.name;
    out.owner = uvc::owner() as u32;
    out.bulk = (c.info.n_alts == 0 && c.info.bulk.is_some()) as u32;
    if let Some(ch) = c.choice {
        out.format = cam_format_code(ch.format);
        out.width = ch.width as u32;
        out.height = ch.height as u32;
        out.interval = ch.interval;
        out.max_frame_bytes = ch.max_frame_bytes;
    }
    if let Some(st) = c.stream.as_ref() {
        out.format = st.format;
        out.width = st.width;
        out.height = st.height;
        out.max_frame_bytes = st.back.len() as u32;
    }
    out
}

/// Start streaming (no-op if already streaming).
pub fn camera_start() -> Result<(), CamError> {
    if !ACTIVE.load(Ordering::Acquire) {
        return Err(CamError::NoDevice);
    }
    let mut g = XHCI.lock();
    let Some(x) = g.as_mut() else { return Err(CamError::NoDevice) };
    x.service_hotplug();
    x.cam_start()
}

/// Stop streaming and free the frame buffers.
pub fn camera_stop() {
    if !ACTIVE.load(Ordering::Acquire) {
        return;
    }
    {
        let mut g = XHCI.lock();
        let Some(x) = g.as_mut() else { return };
        x.cam_stop_hw(mikro_abi::CAM_STATE_IDLE);
        if let Some(c) = x.camera.as_mut() {
            c.spare = None;
        }
    }
    uvc::store_release();
}
