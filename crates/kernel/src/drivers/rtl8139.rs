//! Real RTL8139 (Realtek 0x10EC:0x8139) NIC driver for MikroOS.
//!
//! This is a genuine hardware driver: it probes PCI config space for the card,
//! enables bus-mastering DMA, allocates physically-contiguous RX/TX DMA buffers,
//! programs the chip's registers, and actually transmits and receives Ethernet
//! frames over the wire (QEMU SLIRP / real RTL8139).
//!
//! It runs in **polled mode** — `send_frame()` kicks a TX descriptor and waits
//! for TOK; `poll_recv()` drains the RX ring. No mock data, no emulation: if the
//! card or link is absent, calls simply return failure / `None`.

use alloc::vec::Vec;
use spin::Mutex;
use x86_64::instructions::port::Port;

use crate::kernel::memory;

const VENDOR_REALTEK: u16 = 0x10EC;
const DEVICE_8139: u16 = 0x8139;

// RTL8139 register offsets (from the IO base / BAR0).
const REG_IDR0: u16 = 0x00; // MAC address, 6 bytes
const REG_TSD0: u16 = 0x10; // transmit status/command, 4 dwords
const REG_TSAD0: u16 = 0x20; // transmit start address, 4 dwords
const REG_RBSTART: u16 = 0x30; // receive buffer physical start
const REG_CR: u16 = 0x37; // command register
const REG_CAPR: u16 = 0x38; // current address of packet read
const REG_IMR: u16 = 0x3C; // interrupt mask
const REG_ISR: u16 = 0x3E; // interrupt status
const REG_RCR: u16 = 0x44; // receive configuration
const REG_CONFIG1: u16 = 0x52;

// Command register bits.
const CR_RST: u8 = 0x10;
const CR_RE: u8 = 0x08;
const CR_TE: u8 = 0x04;
const CR_BUFE: u8 = 0x01; // RX buffer empty (1 = empty)

// RX config: accept physical/multicast/broadcast, WRAP, unlimited DMA burst.
#[allow(dead_code)]
const RCR_AAP: u32 = 1 << 0; // accept-all (promiscuous) — deliberately not set
const RCR_APM: u32 = 1 << 1;
const RCR_AM: u32 = 1 << 2;
const RCR_AB: u32 = 1 << 3;
const RCR_WRAP: u32 = 1 << 7;
const RCR_MXDMA_UNLIMITED: u32 = 0b111 << 8;
const RCR_RBLEN_8K: u32 = 0b00 << 11; // 8192 + 16 bytes

// ISR bits.
const ISR_ROK: u16 = 0x01;

// 8192 + 16 header + 1500 slack (WRAP mode overruns past the end), rounded to
// 3 pages (12 KiB).
const RX_PAGES: usize = 3;
const RX_CAPACITY: usize = 8192; // logical buffer size programmed via RBLEN
const TX_PAGES: usize = 2; // 4 slots x 2 KiB
const TX_SLOT: usize = 2048;

struct Rtl8139 {
    io: u16,
    mac: [u8; 6],
    rx_virt: u64,
    #[allow(dead_code)] // kept for diagnostics / a future ring re-program
    rx_phys: u64,
    rx_offset: usize,
    tx_virt: u64,
    tx_phys: u64,
    tx_cur: usize,
}

static NIC: Mutex<Option<Rtl8139>> = Mutex::new(None);

// IRQ-context-safe shadow of the IO base + the PCI interrupt line + an IRQ counter.
// Kept outside the NIC Mutex so the interrupt handler can ack the ISR without taking
// a lock (which the interrupted code may hold → deadlock).
use core::sync::atomic::{AtomicU16, AtomicU64, AtomicU8, Ordering as AtOrd};
static NIC_IO: AtomicU16 = AtomicU16::new(0);
static NIC_IRQ_LINE: AtomicU8 = AtomicU8::new(0);
static NIC_IRQ_COUNT: AtomicU64 = AtomicU64::new(0);

/// PCI interrupt line the card is wired to (0 if unknown).
pub fn irq_line() -> u8 {
    NIC_IRQ_LINE.load(AtOrd::Relaxed)
}
/// Number of NIC interrupts serviced (diagnostics).
pub fn irq_count() -> u64 {
    NIC_IRQ_COUNT.load(AtOrd::Relaxed)
}

/// Acknowledge an NIC interrupt: read the ISR and write it back to clear the set
/// bits. Returns the ISR value (0 if the card is absent or this wasn't our IRQ).
/// Raw port I/O only — safe in interrupt context (does not touch the NIC Mutex).
pub fn ack_irq() -> u16 {
    let io = NIC_IO.load(AtOrd::Relaxed);
    if io == 0 {
        return 0;
    }
    unsafe {
        let isr = inw(io + REG_ISR);
        if isr != 0 {
            outw(io + REG_ISR, isr); // RTL8139: write 1s to clear
            NIC_IRQ_COUNT.fetch_add(1, AtOrd::Relaxed);
        }
        isr
    }
}

/// Enable the RX-OK interrupt (IMR). Call only after the IDT handler + PIC unmask
/// for the NIC's line are in place.
pub fn enable_rx_irq() {
    let io = NIC_IO.load(AtOrd::Relaxed);
    if io == 0 {
        return;
    }
    unsafe {
        outw(io + REG_ISR, 0xFFFF); // clear any pending
        outw(io + REG_IMR, ISR_ROK); // RX-OK only
    }
}

// ── Port I/O helpers ─────────────────────────────────────────────────────────

unsafe fn outb(port: u16, val: u8) {
    Port::<u8>::new(port).write(val);
}
unsafe fn inb(port: u16) -> u8 {
    Port::<u8>::new(port).read()
}
unsafe fn outw(port: u16, val: u16) {
    Port::<u16>::new(port).write(val);
}
unsafe fn inw(port: u16) -> u16 {
    Port::<u16>::new(port).read()
}
unsafe fn outl(port: u16, val: u32) {
    Port::<u32>::new(port).write(val);
}
unsafe fn inl(port: u16) -> u32 {
    Port::<u32>::new(port).read()
}

// ── Minimal PCI config space access (ports 0xCF8 / 0xCFC) ─────────────────────

fn pci_read32(bus: u8, slot: u8, func: u8, offset: u8) -> u32 {
    let addr = 0x8000_0000u32
        | ((bus as u32) << 16)
        | ((slot as u32) << 11)
        | ((func as u32) << 8)
        | ((offset as u32) & 0xFC);
    unsafe {
        outl(0xCF8, addr);
        inl(0xCFC)
    }
}

fn pci_write32(bus: u8, slot: u8, func: u8, offset: u8, value: u32) {
    let addr = 0x8000_0000u32
        | ((bus as u32) << 16)
        | ((slot as u32) << 11)
        | ((func as u32) << 8)
        | ((offset as u32) & 0xFC);
    unsafe {
        outl(0xCF8, addr);
        outl(0xCFC, value);
    }
}

/// Scan PCI bus 0 for the RTL8139. Returns (bus, slot, func) if found.
fn pci_find() -> Option<(u8, u8, u8)> {
    for slot in 0u8..32 {
        let id = pci_read32(0, slot, 0, 0x00);
        let vendor = (id & 0xFFFF) as u16;
        let device = (id >> 16) as u16;
        if vendor == VENDOR_REALTEK && device == DEVICE_8139 {
            return Some((0, slot, 0));
        }
    }
    None
}

/// Probe and initialise the card. Returns true on success.
pub fn init() -> bool {
    let Some((bus, slot, func)) = pci_find() else {
        crate::serial_println!("[rtl8139] no RTL8139 found on PCI bus 0");
        return false;
    };

    // Enable I/O space (bit0) and bus mastering (bit2) in the command register.
    let cmd = pci_read32(bus, slot, func, 0x04);
    pci_write32(bus, slot, func, 0x04, cmd | 0x05);

    // BAR0 is the I/O base (bit0 set => I/O space); mask the low bits.
    let bar0 = pci_read32(bus, slot, func, 0x10);
    if bar0 & 0x1 == 0 {
        crate::serial_println!("[rtl8139] BAR0 is not an I/O BAR ({:#x})", bar0);
        return false;
    }
    let io = (bar0 & 0xFFFC) as u16;

    // Allocate physically-contiguous DMA buffers.
    let Some((rx_phys, rx_virt)) = memory::alloc_dma32(RX_PAGES) else {
        crate::serial_println!("[rtl8139] failed to allocate RX DMA buffer");
        return false;
    };
    let Some((tx_phys, tx_virt)) = memory::alloc_dma32(TX_PAGES) else {
        crate::serial_println!("[rtl8139] failed to allocate TX DMA buffer");
        return false;
    };

    unsafe {
        // Power on, then soft-reset and wait for the reset bit to clear.
        outb(io + REG_CONFIG1, 0x00);
        outb(io + REG_CR, CR_RST);
        let mut spins = 0;
        while inb(io + REG_CR) & CR_RST != 0 {
            spins += 1;
            if spins > 1_000_000 {
                crate::serial_println!("[rtl8139] reset timed out");
                return false;
            }
        }

        // Program the RX buffer and configuration.
        outl(io + REG_RBSTART, rx_phys as u32);
        // Not promiscuous (no RCR_AAP): physical-match + broadcast (+multicast) is
        // all DHCP/ARP/IP need, and it keeps other hosts' unicast traffic out of
        // the stack (and out of netd's mirror).
        outl(
            io + REG_RCR,
            RCR_APM | RCR_AM | RCR_AB | RCR_WRAP | RCR_MXDMA_UNLIMITED | RCR_RBLEN_8K,
        );

        // Acknowledge any pending interrupts; mask all (polled mode).
        outw(io + REG_ISR, 0xFFFF);
        outw(io + REG_IMR, 0x0000);

        // Enable receiver and transmitter.
        outb(io + REG_CR, CR_RE | CR_TE);
    }

    // Read the burned-in MAC address from IDR0..5.
    let mut mac = [0u8; 6];
    for (i, b) in mac.iter_mut().enumerate() {
        *b = unsafe { inb(io + REG_IDR0 + i as u16) };
    }

    crate::serial_println!(
        "[rtl8139] up at IO {:#06x} irq-polled MAC {:02x}:{:02x}:{:02x}:{:02x}:{:02x}:{:02x}",
        io,
        mac[0],
        mac[1],
        mac[2],
        mac[3],
        mac[4],
        mac[5]
    );

    *NIC.lock() = Some(Rtl8139 {
        io,
        mac,
        rx_virt,
        rx_phys,
        rx_offset: 0,
        tx_virt,
        tx_phys,
        tx_cur: 0,
    });

    // R6-P3: record the IO base + PCI interrupt line for the interrupt handler, then
    // enable the RX-OK interrupt. The IDT entry + PIC unmask for IRQ 11 are installed
    // at interrupts::init (before this runs). If the card is on a different line the
    // handler simply won't fire and the on-demand poll path still drains RX (safe).
    NIC_IO.store(io, AtOrd::Relaxed);
    let intr_line = (pci_read32(bus, slot, func, 0x3C) & 0xFF) as u8;
    NIC_IRQ_LINE.store(intr_line, AtOrd::Relaxed);
    // Route the card's actual INTx line to the NIC vector (IO-APIC, honouring the
    // MADT override for that line; or unmask it on the 8259).
    let quieted = crate::drivers::pci::disable_intx_on_line(intr_line, (bus, slot, func));
    if quieted > 0 {
        crate::serial_println!("[rtl8139] IRQ {} shared: INTx disabled on {} polled device(s)", intr_line, quieted);
    }
    crate::kernel::interrupts::route_device_irq(intr_line, crate::kernel::interrupts::InterruptIndex::Network);
    crate::serial_println!("[rtl8139] PCI interrupt line = IRQ {} (RX IRQ enabled)", intr_line);
    enable_rx_irq();
    true
}

/// True once the card has been initialised.
pub fn is_up() -> bool {
    NIC.lock().is_some()
}

/// Open the multicast hash filter (MAR0-7 = all ones) so IPv6 Neighbor
/// Discovery (all-nodes / solicited-node groups) reaches us; RCR.AM is already
/// set but the hash table resets to all zeros, which drops every multicast.
pub fn accept_all_multicast() {
    let io = NIC_IO.load(AtOrd::Relaxed);
    if io == 0 {
        return;
    }
    unsafe {
        outl(io + 0x08, 0xffff_ffff);
        outl(io + 0x0c, 0xffff_ffff);
    }
}

/// The card's hardware MAC address, if present.
pub fn mac() -> Option<[u8; 6]> {
    NIC.lock().as_ref().map(|n| n.mac)
}

/// Transmit one Ethernet frame. Pads to the 60-byte minimum. Returns true on
/// TOK (transmit complete).
pub fn send_frame(frame: &[u8]) -> bool {
    let mut guard = NIC.lock();
    let Some(nic) = guard.as_mut() else {
        return false;
    };
    if frame.len() > TX_SLOT {
        return false;
    }

    let slot = nic.tx_cur;
    let len = core::cmp::max(frame.len(), 60);
    let dst = (nic.tx_virt as usize + slot * TX_SLOT) as *mut u8;
    unsafe {
        core::ptr::copy_nonoverlapping(frame.as_ptr(), dst, frame.len());
        if frame.len() < len {
            core::ptr::write_bytes(dst.add(frame.len()), 0, len - frame.len());
        }
    }

    let io = nic.io;
    let tsad = io + REG_TSAD0 + (slot as u16) * 4;
    let tsd = io + REG_TSD0 + (slot as u16) * 4;
    let buf_phys = nic.tx_phys as u32 + (slot * TX_SLOT) as u32;

    unsafe {
        outl(tsad, buf_phys);
        // Writing the size to TSD (with OWN cleared by hw) starts the DMA.
        outl(tsd, len as u32);

        // Poll for TOK (bit 15) — transmit complete.
        let mut spins = 0;
        loop {
            let status = inl(tsd);
            if status & (1 << 15) != 0 {
                break;
            }
            spins += 1;
            if spins > 2_000_000 {
                return false;
            }
        }
    }

    nic.tx_cur = (slot + 1) % 4;
    true
}

/// Drain and return the next received Ethernet frame (CRC stripped), or None if
/// the RX ring is empty. Locks the NIC.
pub fn poll_recv() -> Option<Vec<u8>> {
    let mut guard = NIC.lock();
    drain_one(guard.as_mut()?)
}

/// Like `poll_recv` but **never blocks**: if the NIC lock is held (a net op is
/// mid-receive) it returns `None`. Safe to call from the interrupt handler — the
/// handler must not wait on a lock a preempted thread may hold.
pub fn poll_recv_try() -> Option<Vec<u8>> {
    let mut guard = NIC.try_lock()?;
    drain_one(guard.as_mut()?)
}

/// Drain one frame from the RX ring (caller holds the NIC lock).
fn drain_one(nic: &mut Rtl8139) -> Option<Vec<u8>> {
    let io = nic.io;

    // CR bit0 (BUFE) set => buffer empty.
    if unsafe { inb(io + REG_CR) } & CR_BUFE != 0 {
        return None;
    }

    let base = nic.rx_virt as *const u8;
    let off = nic.rx_offset;

    // 4-byte packet header: [status u16 LE][length u16 LE], length includes the
    // 4-byte Ethernet CRC.
    let status = unsafe { read_u16(base, off) };
    let length = unsafe { read_u16(base, off + 2) } as usize;

    // ROK is bit0 of the per-packet status; a bad/incomplete packet => stop.
    if status & 0x1 == 0 || length < 4 || length > RX_CAPACITY {
        // Resync: reset the read pointer to the chip's current position.
        nic.rx_offset = 0;
        unsafe { outw(io + REG_CAPR, (RX_CAPACITY as u16).wrapping_sub(16)) };
        return None;
    }

    let data_start = off + 4;
    let data_len = length - 4; // strip CRC
    let mut frame = Vec::with_capacity(data_len);
    for i in 0..data_len {
        let idx = (data_start + i) % RX_CAPACITY;
        frame.push(unsafe { *base.add(idx) });
    }

    // Advance to the next packet, 4-byte aligned, wrapping at the logical size.
    let new_off = (off + length + 4 + 3) & !3;
    nic.rx_offset = new_off % RX_CAPACITY;

    // Update CAPR (the chip subtracts 16 from the real read pointer).
    let capr = (nic.rx_offset as u16).wrapping_sub(16);
    unsafe {
        outw(io + REG_CAPR, capr);
        // Acknowledge ROK.
        outw(io + REG_ISR, ISR_ROK);
    }

    Some(frame)
}

unsafe fn read_u16(base: *const u8, off: usize) -> u16 {
    let lo = *base.add(off % RX_CAPACITY) as u16;
    let hi = *base.add((off + 1) % RX_CAPACITY) as u16;
    lo | (hi << 8)
}
