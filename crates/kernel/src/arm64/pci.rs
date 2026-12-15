//! PCI resource assignment. With `-kernel` there is no firmware on QEMU
//! `virt` to program BARs (x86's SeaBIOS does that), so before
//! `drivers::pci` enumerates we walk the host's root bus through ECAM, size
//! every BAR and place it in the windows the DTB's `ranges` describe:
//! 64-bit prefetchable BARs in the 64-bit window (when there is one and it
//! is reachable through the linear map), other memory BARs in the 32-bit
//! window, I/O BARs in the I/O window. Each function's Interrupt Line
//! register gets the GIC SPI its INTx pin reaches through the
//! `interrupt-map` (0xff if none), which `arm64::kernel::interrupts`
//! routes. Then decoding and bus mastering are enabled.

use super::platform::{PciHost, Platform, Window};

/// First I/O port handed out (keeps 0..0xfff free, like x86 legacy I/O).
const PIO_START: u64 = 0x1000;

fn cfg(h: &PciHost, dev: u32, func: u32, off: u32) -> *mut u32 {
    (super::phys_to_virt(h.ecam.base as usize) + ((dev as usize) << 15) + ((func as usize) << 12) + off as usize)
        as *mut u32
}

fn rd(h: &PciHost, dev: u32, func: u32, off: u32) -> u32 {
    unsafe { crate::drivers::mmio::read(cfg(h, dev, func, off)) }
}

fn wr(h: &PciHost, dev: u32, func: u32, off: u32, v: u32) {
    unsafe { crate::drivers::mmio::write(cfg(h, dev, func, off), v) }
}

fn align_up(v: u64, a: u64) -> u64 {
    (v + a - 1) & !(a - 1)
}

/// Bump allocator over one window, in PCI bus addresses.
struct Alloc {
    next: u64,
    end: u64,
}

impl Alloc {
    fn new(w: &Window, skip: u64) -> Alloc {
        if w.present() {
            Alloc { next: w.pci + skip.min(w.size), end: w.pci + w.size }
        } else {
            Alloc { next: 0, end: 0 }
        }
    }

    fn take(&mut self, size: u64, align: u64) -> Option<u64> {
        let base = align_up(self.next, align);
        if size == 0 || base.checked_add(size)? > self.end {
            return None;
        }
        self.next = base + size;
        Some(base)
    }
}

/// Memory windows are only usable when bus and CPU addresses agree: the
/// drivers map a BAR's value as a physical address.
fn identity(w: &Window) -> bool {
    w.present() && w.pci == w.cpu
}

pub fn assign_bars(p: &Platform, h: &PciHost) {
    let mut pio = Alloc::new(&h.io, PIO_START);
    let mut mem32 = if identity(&h.mem32) { Alloc::new(&h.mem32, 0) } else { Alloc::new(&Window::none(), 0) };
    let mem64_ok = identity(&h.mem64) && super::mmu::is_mapped(h.mem64.cpu);
    let mut mem64 = if mem64_ok { Alloc::new(&h.mem64, 0) } else { Alloc::new(&Window::none(), 0) };
    if h.mem32.present() && !identity(&h.mem32) {
        crate::serial_println!("[pci] 32-bit window is translated (pci {:#x} != cpu {:#x}); not used", h.mem32.pci, h.mem32.cpu);
    }
    let (mut count, mut hi_bars, mut routed) = (0, 0, 0);
    for dev in 0..32 {
        for func in 0..8 {
            let id = rd(h, dev, func, 0x00);
            if id & 0xffff == 0xffff {
                if func == 0 {
                    break;
                }
                continue;
            }
            let header = (rd(h, dev, func, 0x0c) >> 16) & 0xff;
            if header & 0x7f == 0 {
                let cmd = rd(h, dev, func, 0x04) & 0xffff;
                wr(h, dev, func, 0x04, cmd & !0x7); // decode off while sizing
                let mut bar = 0;
                while bar < 6 {
                    let off = 0x10 + bar * 4;
                    let orig = rd(h, dev, func, off);
                    wr(h, dev, func, off, 0xffff_ffff);
                    let mask = rd(h, dev, func, off);
                    if mask == 0 || mask == 0xffff_ffff && orig == 0xffff_ffff {
                        wr(h, dev, func, off, orig);
                        bar += 1;
                        continue;
                    }
                    if orig & 1 == 1 {
                        let size = ((!(mask & !0x3)).wrapping_add(1) & 0xffff) as u64;
                        match pio.take(size, size.max(4)) {
                            Some(base) => wr(h, dev, func, off, base as u32),
                            None => crate::serial_println!("[pci] {:02x}.{}: no room for an I/O BAR", dev, func),
                        }
                        bar += 1;
                    } else {
                        let is64 = (orig >> 1) & 3 == 2;
                        let prefetch = orig & 0x8 != 0;
                        let mut size = (!(mask & !0xf)).wrapping_add(1) as u64;
                        if is64 {
                            let hi_off = off + 4;
                            let hi_orig = rd(h, dev, func, hi_off);
                            wr(h, dev, func, hi_off, 0xffff_ffff);
                            let hi_mask = rd(h, dev, func, hi_off);
                            wr(h, dev, func, hi_off, hi_orig);
                            size = (!(((hi_mask as u64) << 32) | (mask & !0xf) as u64)).wrapping_add(1);
                        }
                        let align = size.max(0x1000);
                        let placed = if is64 && prefetch {
                            mem64.take(size, align).map(|b| (b, true)).or_else(|| mem32.take(size, align).map(|b| (b, false)))
                        } else {
                            mem32.take(size, align).map(|b| (b, false))
                        };
                        match placed {
                            Some((base, high)) => {
                                wr(h, dev, func, off, base as u32);
                                if is64 {
                                    wr(h, dev, func, off + 4, (base >> 32) as u32);
                                }
                                hi_bars += high as u32;
                            }
                            None => crate::serial_println!(
                                "[pci] {:02x}.{}: no room for a {:#x}-byte memory BAR", dev, func, size
                            ),
                        }
                        bar += if is64 { 2 } else { 1 };
                    }
                }
                // INTx: pin (1..4) → GIC SPI through the interrupt-map.
                let intr = rd(h, dev, func, 0x3c);
                let pin = (intr >> 8) & 0xff;
                let line = match p.pci_intx(h.bus_start, dev, func, pin) {
                    Some((intid, _)) if pin != 0 && intid >= 32 && intid - 32 < 0xff => {
                        routed += 1;
                        intid - 32
                    }
                    _ => 0xff,
                };
                wr(h, dev, func, 0x3c, (intr & !0xff) | line);
                // I/O + memory decode, bus master.
                wr(h, dev, func, 0x04, (cmd & !0x7) | 0x7);
                count += 1;
            }
            if func == 0 && header & 0x80 == 0 {
                break;
            }
        }
    }
    crate::serial_println!(
        "[pci] aarch64: assigned BARs for {} functions on bus {} ({} in the 64-bit window{}), INTx mapped for {}",
        count,
        h.bus_start,
        hi_bars,
        if h.mem64.present() && !mem64_ok { ": unreachable" } else { "" },
        routed
    );
}
