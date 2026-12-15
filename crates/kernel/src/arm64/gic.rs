//! GIC interrupt controller, version and addresses from the device tree
//! (`platform`):
//!
//! - **GICv2** (`arm,cortex-a15-gic`, `arm,gic-400`): memory-mapped
//!   distributor + CPU interface. SPIs target CPU 0 through ITARGETSR.
//! - **GICv3** (`arm,gic-v3`): distributor with affinity routing (ARE),
//!   the redistributor of this CPU (found by MPIDR in GICR_TYPER, woken via
//!   GICR_WAKER) for SGIs/PPIs, and the ICC_* system-register CPU
//!   interface. SPIs are routed to this CPU's affinity through IROUTER.
//!
//! Everything runs in Group 1 (non-secure IRQ). The timer is the first
//! interrupt; devices add theirs with [`register`] (SPIs, PPIs) or
//! [`set_handler`] (LPIs, enabled by `arm64::msi`'s ITS code).
//!
//! [`init`] = distributor ([`init_dist`]) + this CPU ([`init_cpu`]: the
//! GICv2 CPU interface, or the GICv3 redistributor + ICC_* registers);
//! secondary CPUs only need [`init_cpu`].

use core::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, AtomicUsize, Ordering};

use super::platform::GicVersion;

// Distributor (both versions).
const GICD_CTLR: usize = 0x000;
const GICD_TYPER: usize = 0x004;
const GICD_IGROUPR: usize = 0x080;
const GICD_ISENABLER: usize = 0x100;
const GICD_ICENABLER: usize = 0x180;
const GICD_ICPENDR: usize = 0x280;
const GICD_IPRIORITYR: usize = 0x400;
const GICD_ITARGETSR: usize = 0x800;
const GICD_ICFGR: usize = 0xc00;
const GICD_IROUTER: usize = 0x6000;
const GICD_CTLR_RWP: u32 = 1 << 31;

// GICv2 CPU interface.
const GICC_CTLR: usize = 0x000;
const GICC_PMR: usize = 0x004;
const GICC_BPR: usize = 0x008;
const GICC_IAR: usize = 0x00c;
const GICC_EOIR: usize = 0x010;

// GICv3 redistributor: RD_base frame, then SGI_base 64 KiB above.
const GICR_TYPER: usize = 0x008;
const GICR_WAKER: usize = 0x014;
const GICR_SGI: usize = 0x1_0000;
const WAKER_PROCESSOR_SLEEP: u32 = 1 << 1;
const WAKER_CHILDREN_ASLEEP: u32 = 1 << 2;
const TYPER_VLPIS: u32 = 1 << 1;
const TYPER_LAST: u32 = 1 << 4;

const PRIO: u32 = 0x80;

/// This CPU's redistributor (physical), GICv3 only.
static RDIST: AtomicUsize = AtomicUsize::new(0);
static V3: AtomicBool = AtomicBool::new(false);

/// Device interrupt handlers: (interrupt ID, fn, name, count), ID 0 = free.
const MAX_HANDLERS: usize = 12;
static HANDLER_ID: [AtomicU32; MAX_HANDLERS] = [const { AtomicU32::new(0) }; MAX_HANDLERS];
static HANDLER_FN: [AtomicUsize; MAX_HANDLERS] = [const { AtomicUsize::new(0) }; MAX_HANDLERS];
static HANDLER_COUNT: [AtomicU64; MAX_HANDLERS] = [const { AtomicU64::new(0) }; MAX_HANDLERS];
static mut HANDLER_NAME: [&str; MAX_HANDLERS] = [""; MAX_HANDLERS];

fn rd(base: usize, off: usize) -> u32 {
    unsafe { crate::drivers::mmio::read((super::phys_to_virt(base) + off) as *const u32) }
}

fn wr(base: usize, off: usize, v: u32) {
    unsafe { crate::drivers::mmio::write((super::phys_to_virt(base) + off) as *mut u32, v) }
}

fn dist() -> usize {
    super::platform::get().gic.dist.base as usize
}

fn cpuif() -> usize {
    super::platform::get().gic.cpu.base as usize
}

fn mpidr() -> u64 {
    let v: u64;
    unsafe { core::arch::asm!("mrs {}, mpidr_el1", out(reg) v, options(nomem, nostack)) };
    v
}

/// MPIDR affinity as Aff3.Aff2.Aff1.Aff0 (GICR_TYPER / IROUTER layout
/// without the IRM bit).
fn affinity() -> u64 {
    let m = mpidr();
    ((m >> 32) & 0xff) << 32 | (m & 0xff_ffff)
}

fn wait_rwp(base: usize, off: usize) {
    for _ in 0..1_000_000 {
        if rd(base, off) & GICD_CTLR_RWP == 0 {
            return;
        }
        core::hint::spin_loop();
    }
    crate::serial_println!("[gic] RWP never cleared");
}

pub fn version() -> GicVersion {
    if V3.load(Ordering::Relaxed) {
        GicVersion::V3
    } else {
        GicVersion::V2
    }
}

pub fn name() -> &'static str {
    match version() {
        GicVersion::V2 => "GICv2",
        GicVersion::V3 => "GICv3",
    }
}

/// Bring up the distributor and this (the boot) CPU's interface.
pub fn init() {
    init_dist();
    init_cpu();
}

/// Distributor: once, on the boot CPU.
pub fn init_dist() {
    match super::platform::get().gic.version {
        GicVersion::V2 => init_dist_v2(),
        GicVersion::V3 => init_dist_v3(),
    }
}

/// The calling CPU's interface (and, on GICv3, its redistributor).
pub fn init_cpu() {
    match super::platform::get().gic.version {
        GicVersion::V2 => init_cpu_v2(),
        GicVersion::V3 => init_cpu_v3(),
    }
}

/// Number of interrupt lines the distributor implements.
fn lines(d: usize) -> u32 {
    ((rd(d, GICD_TYPER) & 0x1f) + 1) * 32
}

fn init_dist_v2() {
    let d = dist();
    wr(d, GICD_CTLR, 0);
    // SPIs: disabled, not pending, Group 0 (= IRQ without security), CPU 0.
    for i in (32..lines(d)).step_by(32) {
        wr(d, GICD_ICENABLER + (i as usize / 8), !0);
        wr(d, GICD_ICPENDR + (i as usize / 8), !0);
    }
    wr(d, GICD_CTLR, 1);
}

fn init_cpu_v2() {
    let c = cpuif();
    wr(c, GICC_PMR, 0xf0);
    wr(c, GICC_BPR, 0);
    wr(c, GICC_CTLR, 1);
}

/// Find this CPU's redistributor by walking the regions' frames.
fn find_redistributor() -> Option<usize> {
    let g = &super::platform::get().gic;
    let want = affinity();
    for r in &g.redist[..g.nredist] {
        let mut frame = r.base as usize;
        while frame < r.end() as usize {
            let lo = rd(frame, GICR_TYPER);
            let hi = rd(frame, GICR_TYPER + 4);
            if hi as u64 == want {
                return Some(frame);
            }
            if lo & TYPER_LAST != 0 {
                break;
            }
            frame += match g.redist_stride {
                0 if lo & TYPER_VLPIS != 0 => 0x4_0000,
                0 => 0x2_0000,
                s => s as usize,
            };
        }
    }
    None
}

fn init_dist_v3() {
    let d = dist();
    // Distributor: off, then affinity routing + both Group 1 enables (bit 0
    // is EnableGrp0/EnableGrp1NS depending on the security view; enabling
    // Group 1A/1 and ARE is what non-secure EL1 needs either way).
    wr(d, GICD_CTLR, 0);
    wait_rwp(d, GICD_CTLR);
    for i in (32..lines(d)).step_by(32) {
        wr(d, GICD_ICENABLER + (i as usize / 8), !0);
        wr(d, GICD_ICPENDR + (i as usize / 8), !0);
        wr(d, GICD_IGROUPR + (i as usize / 8), !0);
    }
    wait_rwp(d, GICD_CTLR);
    wr(d, GICD_CTLR, (1 << 4) | (1 << 1) | 1);
    wait_rwp(d, GICD_CTLR);
    V3.store(true, Ordering::Relaxed);
}

fn init_cpu_v3() {
    let r = match find_redistributor() {
        Some(r) => r,
        None => panic!("GICv3: no redistributor for MPIDR {:#x}", mpidr()),
    };
    RDIST.store(r, Ordering::Relaxed);
    // Wake it.
    wr(r, GICR_WAKER, rd(r, GICR_WAKER) & !WAKER_PROCESSOR_SLEEP);
    for _ in 0..1_000_000 {
        if rd(r, GICR_WAKER) & WAKER_CHILDREN_ASLEEP == 0 {
            break;
        }
        core::hint::spin_loop();
    }
    let sgi = r + GICR_SGI;
    wr(sgi, GICD_ICENABLER, !0);
    wr(sgi, GICD_ICPENDR, !0);
    wr(sgi, GICD_IGROUPR, !0);

    // CPU interface: system registers on, priority mask, Group 1 on.
    unsafe {
        let mut sre: u64;
        core::arch::asm!("mrs {}, icc_sre_el1", out(reg) sre, options(nomem, nostack));
        core::arch::asm!("msr icc_sre_el1, {}", "isb", in(reg) sre | 1, options(nomem, nostack));
        core::arch::asm!("mrs {}, icc_sre_el1", out(reg) sre, options(nomem, nostack));
        if sre & 1 == 0 {
            panic!("GICv3: ICC_SRE_EL1.SRE stuck at 0 (no system-register interface)");
        }
        core::arch::asm!(
            "msr icc_pmr_el1, {pmr}",
            "msr icc_bpr1_el1, xzr",
            "msr icc_ctlr_el1, xzr",
            "msr icc_igrpen1_el1, {one}",
            "isb",
            pmr = in(reg) 0xf0u64,
            one = in(reg) 1u64,
            options(nomem, nostack)
        );
    }
}

/// This CPU's redistributor (physical; GICv3, after [`init`]).
pub fn redistributor() -> usize {
    RDIST.load(Ordering::Relaxed)
}

fn set_priority(base: usize, intid: u32) {
    let off = GICD_IPRIORITYR + (intid as usize & !3);
    let shift = (intid % 4) * 8;
    let v = rd(base, off) & !(0xff << shift);
    wr(base, off, v | (PRIO << shift));
}

/// Enable interrupt `intid` (PPI 16..31 or SPI 32+) on this CPU; SPIs are
/// configured edge- or level-triggered and routed here.
pub fn enable(intid: u32, edge: bool) {
    let d = dist();
    if V3.load(Ordering::Relaxed) && intid < 32 {
        let sgi = RDIST.load(Ordering::Relaxed) + GICR_SGI;
        set_priority(sgi, intid);
        wr(sgi, GICD_ISENABLER, 1 << intid);
        return;
    }
    if intid >= 32 {
        let cfg = GICD_ICFGR + (intid as usize / 16) * 4;
        let shift = (intid % 16) * 2 + 1;
        let v = rd(d, cfg) & !(1 << shift);
        wr(d, cfg, v | ((edge as u32) << shift));
        if V3.load(Ordering::Relaxed) {
            let a = affinity();
            let off = GICD_IROUTER + intid as usize * 8;
            wr(d, off, a as u32);
            wr(d, off + 4, (a >> 32) as u32);
        } else {
            let off = GICD_ITARGETSR + (intid as usize & !3);
            let shift = (intid % 4) * 8;
            let v = rd(d, off) & !(0xff << shift);
            wr(d, off, v | (1 << shift));
        }
    }
    set_priority(d, intid);
    wr(d, GICD_ISENABLER + (intid as usize / 32) * 4, 1 << (intid % 32));
}

/// Mask interrupt `intid`.
pub fn disable(intid: u32) {
    if V3.load(Ordering::Relaxed) && intid < 32 {
        wr(RDIST.load(Ordering::Relaxed) + GICR_SGI, GICD_ICENABLER, 1 << intid);
    } else {
        wr(dist(), GICD_ICENABLER + (intid as usize / 32) * 4, 1 << (intid % 32));
    }
}

/// Install `handler` for `intid` without enabling it (LPIs). It runs in
/// IRQ context; the interrupt is EOId after it returns.
pub fn set_handler(intid: u32, name: &'static str, handler: fn()) -> bool {
    for (i, (id, f)) in HANDLER_ID.iter().zip(HANDLER_FN.iter()).enumerate() {
        let cur = id.load(Ordering::Acquire);
        if cur == intid || cur == 0 {
            f.store(handler as usize, Ordering::Release);
            unsafe { (*core::ptr::addr_of_mut!(HANDLER_NAME))[i] = name };
            id.store(intid, Ordering::Release);
            return true;
        }
    }
    false
}

/// Route device interrupt `intid` (SPI or PPI) to `handler` and enable it.
pub fn register(intid: u32, edge: bool, name: &'static str, handler: fn()) -> bool {
    if !set_handler(intid, name, handler) {
        return false;
    }
    enable(intid, edge);
    true
}

/// (name, interrupt ID, count) of every registered device interrupt.
pub fn stats() -> impl Iterator<Item = (&'static str, u32, u64)> {
    (0..MAX_HANDLERS).filter_map(|i| {
        let id = HANDLER_ID[i].load(Ordering::Acquire);
        (id != 0).then(|| (unsafe { (*core::ptr::addr_of!(HANDLER_NAME))[i] }, id, HANDLER_COUNT[i].load(Ordering::Relaxed)))
    })
}

fn ack() -> u32 {
    if V3.load(Ordering::Relaxed) {
        let v: u64;
        unsafe { core::arch::asm!("mrs {}, icc_iar1_el1", out(reg) v, options(nomem, nostack)) };
        v as u32
    } else {
        rd(cpuif(), GICC_IAR)
    }
}

fn eoi(iar: u32) {
    if V3.load(Ordering::Relaxed) {
        unsafe { core::arch::asm!("msr icc_eoir1_el1, {}", "isb", in(reg) iar as u64, options(nomem, nostack)) };
    } else {
        wr(cpuif(), GICC_EOIR, iar);
    }
}

/// Acknowledge and dispatch one IRQ. The timer EOIs first: its path may
/// switch to another task and never return here.
pub fn handle_irq(frame: &mut super::exceptions::TrapFrame, from_user: bool) {
    let iar = ack();
    let id = iar & 0xff_ffff;
    if (1020..1024).contains(&id) {
        return;
    }
    if id == super::platform::get().timer_virt {
        eoi(iar);
        super::timer::on_tick();
        crate::kernel::interrupts::timer_tick(frame, from_user);
        return;
    }
    let slot = HANDLER_ID.iter().position(|h| h.load(Ordering::Acquire) == id);
    match slot.map(|i| (i, HANDLER_FN[i].load(Ordering::Acquire))) {
        Some((i, f)) if f != 0 => {
            if HANDLER_COUNT[i].fetch_add(1, Ordering::Relaxed) == 0 {
                crate::serial_println!(
                    "[gic] first interrupt from {} (INTID {})",
                    unsafe { (*core::ptr::addr_of!(HANDLER_NAME))[i] }, id
                );
            }
            let f: fn() = unsafe { core::mem::transmute(f) };
            f();
        }
        _ => {
            crate::serial_println!("[gic] unexpected irq {}", id);
            disable(id);
        }
    }
    eoi(iar);
}
