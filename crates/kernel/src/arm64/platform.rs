//! Hardware discovery from the device tree.
//!
//! [`discover`] runs once, early in `kmain` (before the heap), on the DTB at
//! a physical address — the one the MikroOS UEFI loader handed over
//! (`kernel::handoff`), else the base of RAM where QEMU `-kernel` puts it —
//! and fills one [`Platform`]. Everything in `arm64/` that used to hard-code
//! QEMU `virt` addresses reads it instead:
//!
//! | what | from |
//! |---|---|
//! | console UART | `/chosen/stdout-path` (or the first `arm,pl011`) |
//! | GIC | `arm,gic-v3` (dist + redistributor regions) or `arm,cortex-a15-gic` / `arm,gic-400` (dist + CPU interface) |
//! | timer PPIs | `/timer` `interrupts` (secure, non-secure, virtual, hyp) |
//! | PCIe | `pci-host-ecam-generic`: `reg` (ECAM), `bus-range`, `ranges` (I/O, 32- and 64-bit memory), `interrupt-map` + mask (INTx → GIC SPI) |
//! | RTC | `arm,pl031` |
//! | power key | `gpio-keys` child with `linux,code` = KEY_POWER → its `gpios` controller (`arm,pl061`) and line |
//! | PSCI conduit | `/psci` `method` (`hvc` / `smc`) |
//! | RAM | every `device_type = "memory"` node, all `reg` ranges |
//! | reserved | `/reserved-memory` children, the header's `/memreserve/` and the DTB itself |
//! | CPUs | `/cpus/cpu@*` `reg` (MPIDR affinity) |
//! | command line | `/chosen/bootargs` (applied by `kernel::bootcfg`) |
//!
//! Without a usable DTB every field keeps the QEMU `virt` default
//! ([`Platform::QEMU_VIRT`]), so the kernel still boots there.

use super::fdt::{Fdt, Node};

pub const MAX_RAM: usize = 8;
pub const MAX_RESERVED: usize = 16;
pub const MAX_CPUS: usize = 16;
pub const MAX_REDIST: usize = 4;
pub const MAX_INTX: usize = 32;

/// The DTB's default home on QEMU `virt` (`-kernel` boots).
pub const QEMU_DTB_PHYS: u64 = 0x4000_0000;

#[derive(Clone, Copy, Default, Debug)]
pub struct Range {
    pub base: u64,
    pub size: u64,
}

impl Range {
    pub const fn new(base: u64, size: u64) -> Range {
        Range { base, size }
    }
    pub const fn end(&self) -> u64 {
        self.base + self.size
    }
    pub const fn is_empty(&self) -> bool {
        self.size == 0
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum GicVersion {
    V2,
    V3,
}

#[derive(Clone, Copy)]
pub struct Gic {
    pub version: GicVersion,
    pub dist: Range,
    /// GICv2 CPU interface (unused on v3: the ICC_* system registers).
    pub cpu: Range,
    /// GICv3 redistributor regions.
    pub redist: [Range; MAX_REDIST],
    pub nredist: usize,
    /// `redistributor-stride` (0 = derive from GICR_TYPER).
    pub redist_stride: u64,
    /// MSI controller: GICv2m frame (`arm,gic-v2m-frame`) or GICv3 ITS
    /// (`arm,gic-v3-its`) base, 0 = none.
    pub v2m: u64,
    pub its: u64,
}

/// A PCI address window: CPU physical base, PCI bus address, size.
#[derive(Clone, Copy, Default)]
pub struct Window {
    pub cpu: u64,
    pub pci: u64,
    pub size: u64,
}

impl Window {
    pub const fn none() -> Window {
        Window { cpu: 0, pci: 0, size: 0 }
    }
    pub fn present(&self) -> bool {
        self.size != 0
    }
}

/// One INTx route of the PCIe host's `interrupt-map` (already masked).
#[derive(Clone, Copy, Default)]
pub struct Intx {
    /// phys.hi of the child unit address (bus/device/function bits).
    pub addr_hi: u32,
    /// INTA..INTD = 1..4.
    pub pin: u32,
    /// GIC interrupt ID (SPI n = 32 + n).
    pub intid: u32,
    pub edge: bool,
}

#[derive(Clone, Copy)]
pub struct PciHost {
    pub ecam: Range,
    pub bus_start: u32,
    pub bus_end: u32,
    pub io: Window,
    pub mem32: Window,
    pub mem64: Window,
    pub map_mask: [u32; 4],
    pub intx: [Intx; MAX_INTX],
    pub nintx: usize,
    /// `msi-map` (first entry): requester IDs from `rid_base` map to MSI
    /// controller device IDs from `msi_base`.
    pub msi_rid_base: u32,
    pub msi_base: u32,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Conduit {
    Hvc,
    Smc,
    /// No `/psci` node: power off/reset are unavailable.
    None,
}

#[derive(Clone, Copy)]
pub struct PowerKey {
    /// PL061 base.
    pub gpio: u64,
    /// The PL061's GIC interrupt ID.
    pub intid: u32,
    /// GPIO line the key is wired to.
    pub line: u32,
}

#[derive(Clone, Copy)]
pub struct Platform {
    /// Where this came from: false = built-in QEMU `virt` defaults.
    pub from_dtb: bool,
    pub dtb: Range,
    pub model: &'static str,
    pub uart: u64,
    pub gic: Gic,
    /// Generic-timer interrupt IDs (PPI n = 16 + n).
    pub timer_virt: u32,
    pub timer_phys: u32,
    pub pci: Option<PciHost>,
    pub rtc: u64,
    pub fw_cfg: u64,
    pub power_key: Option<PowerKey>,
    pub psci: Conduit,
    pub ram: [Range; MAX_RAM],
    pub nram: usize,
    pub reserved: [Range; MAX_RESERVED],
    pub nreserved: usize,
    pub cpus: [u64; MAX_CPUS],
    pub ncpus: usize,
    pub cmdline: &'static str,
}

const fn virt_pci() -> PciHost {
    PciHost {
        ecam: Range::new(0x40_1000_0000, 0x1000_0000),
        bus_start: 0,
        bus_end: 255,
        io: Window { cpu: 0x3eff_0000, pci: 0, size: 0x1_0000 },
        mem32: Window { cpu: 0x1000_0000, pci: 0x1000_0000, size: 0x2eff_0000 },
        mem64: Window::none(),
        map_mask: [0; 4],
        intx: [Intx { addr_hi: 0, pin: 0, intid: 0, edge: false }; MAX_INTX],
        nintx: 0,
        msi_rid_base: 0,
        msi_base: 0,
    }
}

impl Platform {
    /// QEMU `virt` (gic-version=2, highmem) as the port hard-coded it.
    pub const QEMU_VIRT: Platform = Platform {
        from_dtb: false,
        dtb: Range::new(0, 0),
        model: "QEMU virt (built-in defaults)",
        uart: 0x0900_0000,
        gic: Gic {
            version: GicVersion::V2,
            dist: Range::new(0x0800_0000, 0x1_0000),
            cpu: Range::new(0x0801_0000, 0x1_0000),
            redist: [Range::new(0, 0); MAX_REDIST],
            nredist: 0,
            redist_stride: 0,
            v2m: 0,
            its: 0,
        },
        timer_virt: 27,
        timer_phys: 30,
        pci: Some(virt_pci()),
        rtc: 0x0901_0000,
        fw_cfg: 0x0902_0000,
        power_key: None,
        psci: Conduit::Hvc,
        ram: [Range::new(0x4000_0000, 1 << 30), Range::new(0, 0), Range::new(0, 0), Range::new(0, 0),
              Range::new(0, 0), Range::new(0, 0), Range::new(0, 0), Range::new(0, 0)],
        nram: 1,
        reserved: [Range::new(0, 0); MAX_RESERVED],
        nreserved: 0,
        cpus: [0; MAX_CPUS],
        ncpus: 1,
        cmdline: "",
    };

    pub fn ram(&self) -> &[Range] {
        &self.ram[..self.nram]
    }

    pub fn reserved(&self) -> &[Range] {
        &self.reserved[..self.nreserved]
    }

    pub fn cpus(&self) -> &[u64] {
        &self.cpus[..self.ncpus]
    }

    /// Every MMIO range the kernel touches (for the linear map).
    pub fn device_ranges(&self) -> impl Iterator<Item = Range> + '_ {
        let g = &self.gic;
        let pci = self.pci.as_ref();
        [
            Range::new(self.uart, 0x1000),
            g.dist,
            g.cpu,
            Range::new(self.rtc, 0x1000),
            Range::new(self.fw_cfg, 0x1000),
            self.power_key.map_or(Range::default(), |k| Range::new(k.gpio, 0x1000)),
            pci.map_or(Range::default(), |p| p.ecam),
            pci.map_or(Range::default(), |p| Range::new(p.io.cpu, p.io.size)),
            pci.map_or(Range::default(), |p| Range::new(p.mem32.cpu, p.mem32.size)),
            pci.map_or(Range::default(), |p| Range::new(p.mem64.cpu, p.mem64.size)),
        ]
        .into_iter()
        .chain(g.redist[..g.nredist].iter().copied())
        .chain([Range::new(g.v2m, 0x1000), Range::new(g.its, 0x2_0000)])
        .filter(|r| r.base != 0 && !r.is_empty())
    }

    /// The GIC interrupt (ID, edge-triggered) PCI function `dev`.`func` on
    /// the host's root bus raises for INTx `pin` (1 = INTA), per the
    /// `interrupt-map`.
    pub fn pci_intx(&self, bus: u32, dev: u32, func: u32, pin: u32) -> Option<(u32, bool)> {
        let p = self.pci.as_ref()?;
        let hi = ((bus << 16) | (dev << 11) | (func << 8)) & p.map_mask[0];
        let pin = pin & p.map_mask[3];
        p.intx[..p.nintx].iter().find(|e| e.addr_hi == hi && e.pin == pin).map(|e| (e.intid, e.edge))
    }
}

static mut PLATFORM: Platform = Platform::QEMU_VIRT;

/// The discovered platform (QEMU `virt` defaults before/without
/// [`discover`]).
pub fn get() -> &'static Platform {
    unsafe { &*core::ptr::addr_of!(PLATFORM) }
}

/// GIC interrupt specifier (`<type number flags>`) → (interrupt ID, edge).
fn gic_intid(spec: &[u32; 4], n: usize) -> Option<(u32, bool)> {
    if n < 2 {
        return None;
    }
    let id = match spec[0] {
        0 => 32 + spec[1],
        1 => 16 + spec[1],
        _ => return None,
    };
    let edge = n >= 3 && spec[2] & 0x3 != 0;
    Some((id, edge))
}

fn push<T: Copy>(arr: &mut [T], n: &mut usize, v: T) {
    if *n < arr.len() {
        arr[*n] = v;
        *n += 1;
    }
}

/// Parse the DTB at physical `dtb_phys` (must already be mapped in the
/// linear map). Returns false — and leaves the defaults — if there is none.
pub fn discover(dtb_phys: u64) -> bool {
    let fdt = match unsafe { Fdt::at(super::phys_to_virt(dtb_phys as usize)) } {
        Some(f) => f,
        None => return false,
    };
    let mut p = Platform::QEMU_VIRT;
    p.from_dtb = true;
    p.dtb = Range::new(dtb_phys, fdt.size() as u64);
    p.model = fdt.prop(fdt.root(), "model").map_or("unknown", |m| m.str());

    // RAM: every memory node, every range.
    p.nram = 0;
    for n in fdt.nodes() {
        if fdt.prop(n, "device_type").map(|v| v.str()) == Some("memory") && fdt.enabled(n) {
            for (base, size) in fdt.reg(n) {
                if size != 0 {
                    push(&mut p.ram, &mut p.nram, Range::new(base, size));
                }
            }
        }
    }
    if p.nram == 0 {
        p.ram[0] = Platform::QEMU_VIRT.ram[0];
        p.nram = 1;
    }

    // Reserved: the DTB, /memreserve/, /reserved-memory.
    push(&mut p.reserved, &mut p.nreserved, p.dtb);
    for (a, s) in fdt.mem_reserve() {
        push(&mut p.reserved, &mut p.nreserved, Range::new(a, s));
    }
    if let Some(rm) = fdt.find_path("/reserved-memory") {
        for c in fdt.children(rm) {
            for i in 0..fdt.reg(c).count() {
                if let Some((a, s)) = fdt.reg_phys(c, i) {
                    push(&mut p.reserved, &mut p.nreserved, Range::new(a, s));
                }
            }
        }
    }

    // CPUs.
    if let Some(cpus) = fdt.find_path("/cpus") {
        p.ncpus = 0;
        for c in fdt.children(cpus) {
            if fdt.prop(c, "device_type").map(|v| v.str()) == Some("cpu") && fdt.enabled(c) {
                if let Some((mpidr, _)) = fdt.reg(c).next() {
                    push(&mut p.cpus, &mut p.ncpus, mpidr);
                }
            }
        }
        if p.ncpus == 0 {
            p.ncpus = 1;
        }
    }

    // /chosen: command line and console.
    let chosen = fdt.find_path("/chosen");
    p.cmdline = chosen.and_then(|c| fdt.prop(c, "bootargs")).map_or("", |b| b.str().trim());
    let stdout = chosen
        .and_then(|c| fdt.prop(c, "stdout-path").or_else(|| fdt.prop(c, "linux,stdout-path")))
        .and_then(|s| fdt.resolve(s.str()))
        .filter(|&n| fdt.is_compatible(n, "arm,pl011"));
    if let Some(u) = stdout.or_else(|| fdt.find_compatible(&["arm,pl011"])) {
        if let Some((base, _)) = fdt.reg_phys(u, 0) {
            p.uart = base;
        }
    }

    // GIC.
    if let Some(g) = fdt.find_compatible(&["arm,gic-v3"]) {
        let nr = fdt.prop_u32(g, "#redistributor-regions").unwrap_or(1) as usize;
        p.gic = Gic {
            version: GicVersion::V3,
            dist: fdt.reg_phys(g, 0).map_or(p.gic.dist, |(a, s)| Range::new(a, s)),
            cpu: Range::default(),
            redist: [Range::default(); MAX_REDIST],
            nredist: 0,
            redist_stride: fdt.prop(g, "redistributor-stride").and_then(|v| super::fdt::cells(v.value, 0, 2)).unwrap_or(0),
            v2m: 0,
            its: fdt.find_compatible(&["arm,gic-v3-its"]).and_then(|n| fdt.reg_phys(n, 0)).map_or(0, |r| r.0),
        };
        for i in 0..nr {
            if let Some((a, s)) = fdt.reg_phys(g, 1 + i) {
                push(&mut p.gic.redist, &mut p.gic.nredist, Range::new(a, s));
            }
        }
    } else if let Some(g) = fdt.find_compatible(&["arm,cortex-a15-gic", "arm,gic-400", "arm,cortex-a9-gic", "arm,cortex-a7-gic"]) {
        p.gic.version = GicVersion::V2;
        if let Some((a, s)) = fdt.reg_phys(g, 0) {
            p.gic.dist = Range::new(a, s);
        }
        if let Some((a, s)) = fdt.reg_phys(g, 1) {
            p.gic.cpu = Range::new(a, s);
        }
        p.gic.v2m = fdt.find_compatible(&["arm,gic-v2m-frame"]).and_then(|n| fdt.reg_phys(n, 0)).map_or(0, |r| r.0);
    }

    // Generic timer: secure phys, non-secure phys, virtual, hyp.
    if let Some(t) = fdt.find_compatible(&["arm,armv8-timer", "arm,armv7-timer"]) {
        if let Some((id, _)) = fdt.interrupt(t, 1).and_then(|(s, n)| gic_intid(&s, n)) {
            p.timer_phys = id;
        }
        if let Some((id, _)) = fdt.interrupt(t, 2).and_then(|(s, n)| gic_intid(&s, n)) {
            p.timer_virt = id;
        }
    }

    // PSCI.
    p.psci = match fdt.find_compatible(&["arm,psci-1.0", "arm,psci-0.2", "arm,psci"]) {
        Some(n) => match fdt.prop(n, "method").map(|m| m.str()) {
            Some("smc") => Conduit::Smc,
            Some("hvc") => Conduit::Hvc,
            _ => Conduit::None,
        },
        None => Conduit::None,
    };

    // RTC, fw_cfg.
    p.rtc = fdt.find_compatible(&["arm,pl031"]).and_then(|n| fdt.reg_phys(n, 0)).map_or(0, |r| r.0);
    p.fw_cfg = fdt.find_compatible(&["qemu,fw-cfg-mmio"]).and_then(|n| fdt.reg_phys(n, 0)).map_or(0, |r| r.0);

    // PCIe host.
    p.pci = fdt.find_compatible(&["pci-host-ecam-generic"]).and_then(|n| pci_host(&fdt, n));

    // Power key: a gpio-keys child with KEY_POWER on a PL061.
    p.power_key = None;
    const KEY_POWER: u32 = 116;
    if let Some(keys) = fdt.find_compatible(&["gpio-keys"]) {
        for k in fdt.children(keys) {
            if fdt.prop_u32(k, "linux,code") != Some(KEY_POWER) {
                continue;
            }
            let gpios = match fdt.prop(k, "gpios") {
                Some(g) => g.value,
                None => continue,
            };
            let ctrl = super::fdt::be32(gpios, 0).and_then(|ph| fdt.by_phandle(ph));
            let line = super::fdt::be32(gpios, 4);
            if let (Some(ctrl), Some(line)) = (ctrl, line) {
                if fdt.is_compatible(ctrl, "arm,pl061") {
                    let base = fdt.reg_phys(ctrl, 0).map(|r| r.0);
                    let irq = fdt.interrupt(ctrl, 0).and_then(|(s, n)| gic_intid(&s, n));
                    if let (Some(gpio), Some((intid, _))) = (base, irq) {
                        p.power_key = Some(PowerKey { gpio, intid, line });
                    }
                }
            }
        }
    }

    unsafe { PLATFORM = p };
    true
}

fn pci_host(fdt: &Fdt, n: Node) -> Option<PciHost> {
    let (ecam_base, ecam_size) = fdt.reg_phys(n, 0)?;
    let mut h = PciHost {
        ecam: Range::new(ecam_base, ecam_size),
        bus_start: 0,
        bus_end: ((ecam_size >> 20).max(1) - 1).min(255) as u32,
        io: Window::none(),
        mem32: Window::none(),
        mem64: Window::none(),
        map_mask: [!0; 4],
        intx: [Intx::default(); MAX_INTX],
        nintx: 0,
        msi_rid_base: 0,
        msi_base: 0,
    };
    if let Some(m) = fdt.prop(n, "msi-map") {
        h.msi_rid_base = super::fdt::be32(m.value, 0).unwrap_or(0);
        h.msi_base = super::fdt::be32(m.value, 8).unwrap_or(0);
    }
    if let Some(br) = fdt.prop(n, "bus-range") {
        h.bus_start = super::fdt::be32(br.value, 0)?;
        h.bus_end = super::fdt::be32(br.value, 4)?.min(h.bus_start + (ecam_size >> 20) as u32 - 1);
    }

    // ranges: <phys.hi phys.mid phys.lo> <parent address> <size (2 cells)>.
    let parent = fdt.parent(n)?;
    let (pac, _) = fdt.child_cells(parent);
    let (_, csc) = fdt.child_cells(n);
    if let Some(r) = fdt.prop(n, "ranges") {
        let stride = 3 + pac + csc;
        for i in 0..r.value.len() / (stride * 4) {
            let v = r.value;
            let hi = super::fdt::be32(v, i * stride * 4)?;
            let pci = super::fdt::cells(v, i * stride + 1, 2)?;
            let cpu = fdt.translate(parent, super::fdt::cells(v, i * stride + 3, pac)?)?;
            let size = super::fdt::cells(v, i * stride + 3 + pac, csc)?;
            let w = Window { cpu, pci, size };
            match (hi >> 24) & 3 {
                1 => h.io = w,
                2 => h.mem32 = w,
                3 => h.mem64 = w,
                _ => {}
            }
        }
    }

    // interrupt-map-mask + interrupt-map (only GIC parents are usable).
    if let Some(m) = fdt.prop(n, "interrupt-map-mask") {
        for (k, slot) in h.map_mask.iter_mut().enumerate() {
            *slot = super::fdt::be32(m.value, k * 4).unwrap_or(!0);
        }
    }
    for e in fdt.interrupt_map(n) {
        if e.child_cells != 4 {
            continue;
        }
        if let Some((intid, edge)) = gic_intid(&e.spec, e.spec_cells) {
            let entry = Intx {
                addr_hi: e.child[0] & h.map_mask[0],
                pin: e.child[3] & h.map_mask[3],
                intid,
                edge,
            };
            push(&mut h.intx, &mut h.nintx, entry);
        }
    }
    Some(h)
}

/// One-paragraph boot summary of what was discovered.
pub fn print_summary() {
    let p = get();
    let g = &p.gic;
    crate::serial_println!(
        "[platform] {} ({}), {} CPU(s), PSCI via {:?}",
        p.model,
        if p.from_dtb { "from DTB" } else { "no DTB: built-in defaults" },
        p.ncpus,
        p.psci
    );
    if p.from_dtb {
        crate::serial_println!("[platform]   DTB {:#x} ({} bytes)", p.dtb.base, p.dtb.size);
    }
    for (i, r) in p.ram().iter().enumerate() {
        crate::serial_println!("[platform]   RAM bank {}: {:#x}..{:#x} ({} MiB)", i, r.base, r.end(), r.size >> 20);
    }
    for r in p.reserved() {
        crate::serial_println!("[platform]   reserved {:#x}..{:#x}", r.base, r.end());
    }
    for (i, m) in p.cpus().iter().enumerate().skip(1) {
        crate::serial_println!("[platform]   cpu{} MPIDR {:#x}", i, m);
    }
    crate::serial_println!("[platform]   UART PL011 {:#x}", p.uart);
    match g.version {
        GicVersion::V2 => crate::serial_println!(
            "[platform]   GICv2: dist {:#x}, cpu interface {:#x}, v2m MSI frame {}",
            g.dist.base, g.cpu.base, HexOrNone(g.v2m)
        ),
        GicVersion::V3 => crate::serial_println!(
            "[platform]   GICv3: dist {:#x}, {} redistributor region(s) from {:#x} ({:#x} bytes), ITS {}",
            g.dist.base, g.nredist, g.redist[0].base, g.redist[0].size, HexOrNone(g.its)
        ),
    }
    crate::serial_println!(
        "[platform]   timer: virtual PPI {} (INTID {}), physical INTID {}",
        p.timer_virt.wrapping_sub(16), p.timer_virt, p.timer_phys
    );
    match &p.pci {
        Some(h) => {
            crate::serial_println!(
                "[platform]   PCIe ECAM {:#x} ({} MiB) buses {}..{}; I/O {:#x}+{:#x}; mem32 {:#x}+{:#x}; mem64 {}",
                h.ecam.base, h.ecam.size >> 20, h.bus_start, h.bus_end,
                h.io.cpu, h.io.size, h.mem32.cpu, h.mem32.size,
                if h.mem64.present() { "present" } else { "none" }
            );
            if h.mem64.present() {
                crate::serial_println!("[platform]   PCIe mem64 {:#x}+{:#x}", h.mem64.cpu, h.mem64.size);
            }
            crate::serial_println!("[platform]   PCIe INTx: {} interrupt-map entries", h.nintx);
        }
        None => crate::serial_println!("[platform]   PCIe: none"),
    }
    crate::serial_println!(
        "[platform]   RTC PL031 {}; fw_cfg {}",
        HexOrNone(p.rtc),
        HexOrNone(p.fw_cfg)
    );
    match p.power_key {
        Some(k) => crate::serial_println!(
            "[platform]   power key: PL061 {:#x} line {}, INTID {}",
            k.gpio, k.line, k.intid
        ),
        None => crate::serial_println!("[platform]   power key: none"),
    }
    crate::serial_println!("[platform]   cmdline: \"{}\"", p.cmdline);
}

/// An address, or "none" for 0.
struct HexOrNone(u64);

impl core::fmt::Display for HexOrNone {
    fn fmt(&self, f: &mut core::fmt::Formatter) -> core::fmt::Result {
        match self.0 {
            0 => f.write_str("none"),
            v => write!(f, "{:#x}", v),
        }
    }
}
