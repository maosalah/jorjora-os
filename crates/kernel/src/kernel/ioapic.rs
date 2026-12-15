//! IO-APIC interrupt routing (with an 8259 PIC fallback).
//!
//! [`init`] (BSP, after ACPI + local-APIC init) discovers every IO-APIC from the
//! ACPI MADT, masks all of their redirection entries, and — if at least one is
//! usable — switches device interrupts over from the legacy 8259 pair:
//!
//! * every ISA line the PIC currently has **unmasked** (and that has an IDT
//!   handler) is re-routed through the IO-APIC to the *same* vector it had on
//!   the PIC (`0x20 + irq`), so the IDT is unchanged;
//! * ISA IRQs honour the MADT **Interrupt Source Overrides** (e.g. QEMU's PIT
//!   IRQ0 → GSI2, PCI lines 5/9/10/11 level/active-high); without an override an
//!   ISA line is edge/active-high and a PCI INTx line ([`route_pci`], fed by the
//!   PCI enumerator's interrupt line) level/active-low;
//! * both PICs are fully masked and the BSP's LINT0 (ExtINT virtual wire) is
//!   masked, so no stray 8259 interrupt can arrive any more;
//! * all routed interrupts target the BSP (physical destination, fixed
//!   delivery) and are acknowledged with a **local-APIC EOI** ([`eoi`]), which
//!   for level-triggered lines also EOIs the IO-APIC.
//!
//! Without an IO-APIC (or local APIC) the kernel stays on the 8259 PIC and the
//! same API ([`unmask`], [`mask`], [`eoi`]) drives the PIC instead.
//!
//! A per-line **storm guard** masks a line that fires more than
//! [`STORM_LIMIT`] times within one 10 ms tick (an unclaimed shared level line
//! would otherwise wedge the BSP); the driver falls back to polling.

use core::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, AtomicU8, Ordering};
use spin::Mutex;
use x86_64::instructions::port::Port;

/// Interrupts per line per tick above which the line is masked as a storm.
/// (A real device here stays far below this — the NIC peaks at ~100/tick;
/// under TCG a stuck level line only reaches ~10k/tick, so 20k never fired.)
pub const STORM_LIMIT: u32 = 2_000;

const MAX_IOAPICS: usize = 4;
const MAX_ISA: usize = 16;

struct IoApic {
    virt: u64,
    gsi_base: u32,
    /// Number of redirection entries.
    count: u32,
    #[allow(dead_code)]
    id: u8,
}

static IOAPICS: Mutex<[Option<IoApic>; MAX_IOAPICS]> = Mutex::new([None, None, None, None]);
static ENABLED: AtomicBool = AtomicBool::new(false);
static BSP_APIC_ID: AtomicU8 = AtomicU8::new(0);

/// Per-ISA-line: GSI it is routed to (u32::MAX = not routed).
static LINE_GSI: [AtomicU32; MAX_ISA] = [const { AtomicU32::new(u32::MAX) }; MAX_ISA];
static LINE_HITS: [AtomicU32; MAX_ISA] = [const { AtomicU32::new(0) }; MAX_ISA];
static LINE_TOTAL: [AtomicU64; MAX_ISA] = [const { AtomicU64::new(0) }; MAX_ISA];
static LINE_LEVEL: [AtomicBool; MAX_ISA] = [const { AtomicBool::new(false) }; MAX_ISA];
/// Legacy line routed to each vector (0xFF = none). A PCI device's line is
/// routed to its driver's fixed vector (e.g. the NIC on line 10 → the "IRQ11"
/// vector), so the storm guard must map vector → line, not vector − offset.
static VECTOR_LINE: [AtomicU8; 256] = [const { AtomicU8::new(0xFF) }; 256];

/// Vector a legacy ISA line is delivered on (same as the remapped PIC).
#[inline]
pub fn isa_vector(irq: u8) -> u8 {
    crate::kernel::interrupts::PIC_1_OFFSET + irq
}

/// True once device interrupts go through the IO-APIC (PIC masked).
#[inline]
pub fn enabled() -> bool {
    ENABLED.load(Ordering::Relaxed)
}

unsafe fn reg_read(virt: u64, reg: u32) -> u32 {
    core::ptr::write_volatile(virt as *mut u32, reg);
    core::ptr::read_volatile((virt + 0x10) as *const u32)
}

unsafe fn reg_write(virt: u64, reg: u32, val: u32) {
    core::ptr::write_volatile(virt as *mut u32, reg);
    core::ptr::write_volatile((virt + 0x10) as *mut u32, val);
}

/// Run `f(virt, pin)` on the IO-APIC that owns `gsi`.
fn with_pin<R>(gsi: u32, f: impl FnOnce(u64, u32) -> R) -> Option<R> {
    x86_64::instructions::interrupts::without_interrupts(|| {
        let ios = IOAPICS.lock();
        for io in ios.iter().flatten() {
            if gsi >= io.gsi_base && gsi < io.gsi_base + io.count {
                return Some(f(io.virt, gsi - io.gsi_base));
            }
        }
        None
    })
}

const RTE_MASKED: u32 = 1 << 16;
const RTE_LEVEL: u32 = 1 << 15;
const RTE_ACTIVE_LOW: u32 = 1 << 13;

fn write_rte(gsi: u32, vector: u8, level: bool, active_low: bool, masked: bool) -> bool {
    let dest = BSP_APIC_ID.load(Ordering::Relaxed) as u32;
    let mut lo = vector as u32; // fixed delivery, physical destination
    if level {
        lo |= RTE_LEVEL;
    }
    if active_low {
        lo |= RTE_ACTIVE_LOW;
    }
    if masked {
        lo |= RTE_MASKED;
    }
    with_pin(gsi, |virt, pin| unsafe {
        // Mask first so a half-written entry can never fire.
        reg_write(virt, 0x10 + 2 * pin, RTE_MASKED);
        reg_write(virt, 0x11 + 2 * pin, dest << 24);
        reg_write(virt, 0x10 + 2 * pin, lo);
    })
    .is_some()
}

fn set_masked(gsi: u32, masked: bool) {
    let _ = with_pin(gsi, |virt, pin| unsafe {
        let lo = reg_read(virt, 0x10 + 2 * pin);
        let new = if masked { lo | RTE_MASKED } else { lo & !RTE_MASKED };
        reg_write(virt, 0x10 + 2 * pin, new);
    });
}

/// (gsi, level, active_low) for ISA `irq`, from the MADT overrides. `pci`
/// selects the bus default used when the override says "conforms to bus" or
/// there is none (ISA: edge/high, PCI: level/low).
fn resolve(irq: u8, pci: bool) -> (u32, bool, bool) {
    let mut gsi = irq as u32;
    let (mut level, mut low) = (pci, pci);
    if let Some(info) = crate::kernel::acpi::info() {
        if let Some(iso) = info.isos.iter().find(|i| i.bus == 0 && i.source == irq) {
            gsi = iso.gsi;
            match iso.flags & 0b11 {
                0b01 => low = false,
                0b11 => low = true,
                _ => {}
            }
            match (iso.flags >> 2) & 0b11 {
                0b01 => level = false,
                0b11 => level = true,
                _ => {}
            }
        }
    }
    (gsi, level, low)
}

fn route(irq: u8, vector: u8, pci: bool) -> bool {
    if irq as usize >= MAX_ISA || !enabled() {
        return false;
    }
    let (gsi, level, low) = resolve(irq, pci);
    if !write_rte(gsi, vector, level, low, false) {
        crate::serial_println!("[ioapic] IRQ{} -> GSI{}: no IO-APIC pin", irq, gsi);
        return false;
    }
    LINE_GSI[irq as usize].store(gsi, Ordering::SeqCst);
    LINE_LEVEL[irq as usize].store(level, Ordering::SeqCst);
    VECTOR_LINE[vector as usize].store(irq, Ordering::SeqCst);
    crate::serial_println!(
        "[ioapic] IRQ{} -> GSI{} vector {:#x} ({}, active-{}) -> APIC {}",
        irq, gsi, vector, if level { "level" } else { "edge" }, if low { "low" } else { "high" },
        BSP_APIC_ID.load(Ordering::Relaxed)
    );
    true
}

/// Route ISA `irq` to `vector` (IO-APIC mode; ISA defaults: edge/high).
pub fn route_isa(irq: u8, vector: u8) -> bool {
    route(irq, vector, false)
}

/// Route a PCI INTx line (the interrupt line the firmware programmed into the
/// device's config space) to `vector` (PCI defaults: level/active-low unless an
/// override says otherwise). In PIC mode the line is just unmasked.
pub fn route_pci(irq_line: u8, vector: u8) -> bool {
    if irq_line == 0 || irq_line as usize >= MAX_ISA {
        return false;
    }
    if enabled() {
        if LINE_GSI[irq_line as usize].load(Ordering::Relaxed) != u32::MAX {
            return true; // already routed (shared line)
        }
        route(irq_line, vector, true)
    } else {
        pic_set_masked(irq_line, false);
        true
    }
}

/// Unmask legacy line `irq` on whichever controller is active (route it to its
/// standard vector first in IO-APIC mode).
pub fn unmask(irq: u8) {
    if irq as usize >= MAX_ISA {
        return;
    }
    if enabled() {
        let gsi = LINE_GSI[irq as usize].load(Ordering::Relaxed);
        if gsi == u32::MAX {
            route_isa(irq, isa_vector(irq));
        } else {
            set_masked(gsi, false);
        }
    } else {
        pic_set_masked(irq, false);
        if irq >= 8 {
            pic_set_masked(2, false); // cascade
        }
    }
}

/// Mask legacy line `irq` on whichever controller is active.
pub fn mask(irq: u8) {
    if irq as usize >= MAX_ISA {
        return;
    }
    if enabled() {
        let gsi = LINE_GSI[irq as usize].load(Ordering::Relaxed);
        if gsi != u32::MAX {
            set_masked(gsi, true);
        }
    } else {
        pic_set_masked(irq, true);
    }
}

fn pic_set_masked(irq: u8, masked: bool) {
    let (port, bit) = if irq < 8 { (0x21u16, irq) } else { (0xA1u16, irq - 8) };
    x86_64::instructions::interrupts::without_interrupts(|| unsafe {
        let mut p = Port::<u8>::new(port);
        let m: u8 = p.read();
        p.write(if masked { m | (1 << bit) } else { m & !(1 << bit) });
    });
}

/// Read the PIC in-service register (OCW3) — to tell real from spurious IRQ7/15.
fn pic_isr() -> u16 {
    unsafe {
        let mut c1 = Port::<u8>::new(0x20);
        let mut c2 = Port::<u8>::new(0xA0);
        c1.write(0x0B);
        c2.write(0x0B);
        ((c2.read() as u16) << 8) | c1.read() as u16
    }
}

/// End-of-interrupt for the legacy-line interrupt delivered on `vector`.
/// Also feeds the storm guard.
#[inline]
pub fn eoi(vector: u8) {
    let off = crate::kernel::interrupts::PIC_1_OFFSET;
    let irq = match VECTOR_LINE[vector as usize].load(Ordering::Relaxed) {
        0xFF => vector.wrapping_sub(off),
        line => line,
    };
    if enabled() {
        if (irq as usize) < MAX_ISA {
            let hits = LINE_HITS[irq as usize].fetch_add(1, Ordering::Relaxed);
            LINE_TOTAL[irq as usize].fetch_add(1, Ordering::Relaxed);
            if hits == STORM_LIMIT && irq != 0 {
                mask(irq);
                crate::serial_println!(
                    "[ioapic] IRQ{} storm ({} interrupts in one tick, level={}): line masked; driver falls back to polling",
                    irq, hits, LINE_LEVEL[irq as usize].load(Ordering::Relaxed)
                );
            }
        }
        crate::kernel::apic::eoi();
    } else {
        unsafe { crate::kernel::interrupts::PICS.lock().notify_end_of_interrupt(vector) };
    }
}

/// EOI for an interrupt on a vector with no driver (spurious / unrouted).
/// PIC mode: a spurious IRQ7/IRQ15 (ISR bit clear) must not be EOI'd (IRQ15 only
/// EOIs the master).
pub fn eoi_unhandled(vector: u8) {
    if enabled() {
        crate::kernel::apic::eoi();
        return;
    }
    let irq = vector.wrapping_sub(crate::kernel::interrupts::PIC_1_OFFSET);
    if irq >= 16 {
        return;
    }
    let isr = pic_isr();
    if isr & (1 << irq) == 0 {
        if irq >= 8 {
            unsafe { Port::<u8>::new(0x20).write(0x20) }; // master saw the cascade
        }
        return;
    }
    unsafe { crate::kernel::interrupts::PICS.lock().notify_end_of_interrupt(vector) };
}

/// Per-tick storm-window reset (BSP timer).
pub fn tick() {
    if enabled() {
        for h in LINE_HITS.iter() {
            h.store(0, Ordering::Relaxed);
        }
    }
}

/// Interrupt counts per routed ISA line (diagnostics).
pub fn line_counts() -> [u64; MAX_ISA] {
    let mut out = [0u64; MAX_ISA];
    for i in 0..MAX_ISA {
        out[i] = LINE_TOTAL[i].load(Ordering::Relaxed);
    }
    out
}

/// Discover the IO-APICs and move device interrupts onto them (see module doc).
/// Must run on the BSP with interrupts disabled or enabled (it disables them
/// around the switch).
pub fn init() {
    if !crate::kernel::apic::is_enabled() {
        crate::serial_println!("[ioapic] no local APIC: staying on the 8259 PIC");
        return;
    }
    let Some(info) = crate::kernel::acpi::info() else {
        crate::serial_println!("[ioapic] no ACPI MADT: staying on the 8259 PIC");
        return;
    };
    if info.ioapics.is_empty() {
        crate::serial_println!("[ioapic] MADT lists no IO-APIC: staying on the 8259 PIC");
        return;
    }
    if bootcfg_forces_pic() {
        crate::serial_println!("[ioapic] boot config irq=pic: staying on the 8259 PIC");
        return;
    }
    BSP_APIC_ID.store(crate::kernel::apic::local_apic_id() as u8, Ordering::SeqCst);

    let mut found = 0;
    {
        let mut ios = IOAPICS.lock();
        for e in info.ioapics.iter().take(MAX_IOAPICS) {
            let Some(virt) = crate::drivers::blockdev::map_mmio(e.address as u64, 0x1000) else {
                crate::serial_println!("[ioapic] cannot map IO-APIC {} @{:#x}", e.id, e.address);
                continue;
            };
            let ver = unsafe { reg_read(virt, 0x01) };
            let count = ((ver >> 16) & 0xFF) + 1;
            if ver == 0xFFFF_FFFF || count == 0 {
                continue;
            }
            // Mask every pin before we enable anything.
            for pin in 0..count {
                unsafe {
                    reg_write(virt, 0x10 + 2 * pin, RTE_MASKED);
                    reg_write(virt, 0x11 + 2 * pin, 0);
                }
            }
            crate::serial_println!(
                "[ioapic] IO-APIC id={} @{:#x} version={:#x} pins={} gsi {}..{}",
                e.id, e.address, ver & 0xFF, count, e.gsi_base, e.gsi_base + count - 1
            );
            ios[found] = Some(IoApic { virt, gsi_base: e.gsi_base, count, id: e.id });
            found += 1;
        }
    }
    if found == 0 {
        crate::serial_println!("[ioapic] no usable IO-APIC: staying on the 8259 PIC");
        return;
    }

    x86_64::instructions::interrupts::without_interrupts(|| {
        // Lines the PIC delivers today (mask bit clear), and the ELCR trigger
        // modes the firmware chose (diagnostics only — the MADT decides).
        let (m1, m2, elcr) = unsafe {
            (
                Port::<u8>::new(0x21).read(),
                Port::<u8>::new(0xA1).read(),
                (Port::<u8>::new(0x4D1).read() as u16) << 8 | Port::<u8>::new(0x4D0).read() as u16,
            )
        };
        let pic_unmasked: u16 = !(((m2 as u16) << 8) | m1 as u16);
        // Fully mask both PICs; from now on they deliver nothing.
        unsafe {
            Port::<u8>::new(0x21).write(0xFF);
            Port::<u8>::new(0xA1).write(0xFF);
        }
        crate::kernel::apic::mask_lint0();
        ENABLED.store(true, Ordering::SeqCst);
        crate::serial_println!(
            "[ioapic] switching from 8259: PIC unmasked lines={:#06x} ELCR={:#06x}",
            pic_unmasked, elcr
        );
        for irq in 0..MAX_ISA as u8 {
            if irq == 2 || pic_unmasked & (1 << irq) == 0 {
                continue;
            }
            if !crate::kernel::interrupts::has_isa_handler(irq) {
                continue;
            }
            // PCI INTx lines are shared and routed by their drivers once the
            // owning device is known (`interrupts::route_device_irq`); never
            // carry them over blindly.
            if matches!(irq, 5 | 9 | 10 | 11) {
                continue;
            }
            // Lines 5/9/10/11 are PCI-routed on PC chipsets: the MADT override
            // (if any) supplies the right trigger mode either way.
            route_isa(irq, isa_vector(irq));
        }
    });
    // Show which PCI functions share which INTx line (storm diagnosis).
    for d in crate::drivers::pci::devices() {
        if d.irq_pin != 0 && d.irq_line != 0 && d.irq_line != 0xFF {
            crate::serial_println!(
                "[ioapic] PCI {:02x}:{:02x}.{} {:04x}:{:04x} INT{} -> line {}{}",
                d.bus, d.dev, d.func, d.vendor, d.device,
                (b'A' + d.irq_pin.saturating_sub(1)) as char, d.irq_line,
                if LINE_GSI[(d.irq_line as usize).min(MAX_ISA - 1)].load(Ordering::Relaxed) != u32::MAX { " (routed)" } else { "" }
            );
        }
    }
    crate::serial_println!("[ioapic] device interrupts now via IO-APIC (EOI via LAPIC); 8259 masked");
}

/// `irq=pic` in the compile-time boot command line keeps the legacy PIC (escape
/// hatch for broken firmware).
fn bootcfg_forces_pic() -> bool {
    match option_env!("MIKRO_BOOT_CMDLINE") {
        Some(s) => s.split_whitespace().any(|kv| kv == "irq=pic"),
        None => false,
    }
}
