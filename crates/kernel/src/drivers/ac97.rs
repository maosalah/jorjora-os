//! AC97 (Intel 82801AA, vendor:device 8086:2415) audio driver — PCM-out only.
//!
//! A genuine hardware driver in the same spirit as `rtl8139.rs`: probes PCI
//! config space for the card, enables bus-mastering DMA, resets and brings up
//! the codec, and drives the bus-master PCM-out channel's buffer descriptor
//! list (BDL) to actually play sample data — no mock/synthetic playback.
//!
//! ## Scope
//!
//! - **PCM-out only.** No recording (PCM-in), no microphone.
//! - **48 kHz / 16-bit / stereo only.** AC97's native rate is a fixed 48 kHz
//!   unless the codec's Variable Rate Audio (VRA) extension is negotiated;
//!   this driver never negotiates VRA, so it only ever plays audio already at
//!   48 kHz. `play()` takes raw PCM already validated as that exact format —
//!   see `mikro_audio::Pcm::is_ac97_native`. Anything else is the caller's
//!   job to reject; this driver does not resample or convert.
//! - **Single-voice, no mixing.** There is one bus-master PCM-out channel and
//!   this driver drives exactly one at a time: calling `play()` while a
//!   previous clip is still playing STOPS it and starts the new one
//!   immediately (last request wins). Short UI feedback sounds (a click, a
//!   notification chime) are exactly the case this is built for; a real
//!   multi-app mixer is a different, much larger project.
//! - **Fully polled, no interrupts.** Like `rtl8139.rs` before it enables its
//!   RX interrupt, and like `virtio_gpu.rs`'s controlq: no IDT/PIC wiring.
//!   Playback itself needs no CPU attention once started — the bus-master
//!   DMA streams the whole clip out on its own — so `play()` only ever
//!   busy-polls for operations that complete in microseconds (resetting or
//!   halting the channel), NEVER for the length of the clip itself. That
//!   matters: a multi-hundred-millisecond busy-spin inside a syscall would
//!   freeze the calling process (the compositor, for a notification sound)
//!   for the sound's whole duration — `play()` kicks the DMA and returns.

use core::sync::atomic::{AtomicBool, Ordering};
use spin::Mutex;
use x86_64::instructions::port::Port;
use x86_64::structures::paging::PhysFrame;
use x86_64::PhysAddr;

use crate::kernel::memory;

const VENDOR_INTEL: u16 = 0x8086;
const DEVICE_AC97: u16 = 0x2415;

// ── NABM (Native Audio Bus Master) register offsets ─────────────────────────
// PCM-OUT channel base = NABM + 0x10.
const PO_BDBAR: u16 = 0x10; // u32: physical base of the buffer descriptor list
const PO_LVI: u16 = 0x15; // u8: last valid index
const PO_SR: u16 = 0x16; // u16: status
const PO_CR: u16 = 0x1B; // u8: control
const GLOB_CNT: u16 = 0x2C; // u32: global control
const GLOB_STA: u16 = 0x30; // u32: global status

const SR_DCH: u16 = 1 << 0; // DMA controller halted
const CR_RPBM: u8 = 1 << 0; // run/pause bus master (1 = run)
const CR_RR: u8 = 1 << 1; // reset registers (self-clearing)
const GLOB_CNT_COLD: u32 = 1 << 1; // 1 = codec out of cold reset
const GLOB_STA_PCR: u32 = 1 << 8; // primary codec ready

// ── NAM (Native Audio Mixer) register offsets ───────────────────────────────
const NAM_MASTER_VOLUME: u16 = 0x02;
const NAM_PCM_OUT_VOLUME: u16 = 0x18;
// PCM Out Volume's per-channel attenuation field width is fixed at 5 bits by
// the AC97 spec for every compliant codec (Master Volume's width varies 4-6
// bits by codec, which is why volume control here drives PCM Out, not
// Master — this is the one volume register whose bit layout every AC97
// codec is guaranteed to agree on). 0 = loudest, 31 = quietest; bit 15 is
// mute, set in addition to max attenuation at volume 0 for true silence.
const PCM_VOL_MAX_ATTEN: u16 = 0x1F;
const PCM_VOL_MUTE: u16 = 1 << 15;

const BDL_ENTRIES: usize = 32; // hardware maximum
const MAX_SAMPLES_PER_ENTRY: u32 = 0xFFFE; // one less than the u16 max, kept even

struct Ac97 {
    nam: u16,
    nabm: u16,
    bdl_virt: u64,
    bdl_phys: u64,
    /// The buffer currently (or most recently) handed to the bus master —
    /// owned by this driver, freed/replaced on the next `play()`. Freeing it
    /// is only safe once the channel is confirmed halted (see `stop()`).
    cur_buf: Option<(u64, usize)>, // (phys base, page count)
}

static AC97: Mutex<Option<Ac97>> = Mutex::new(None);
static INIT_DONE: AtomicBool = AtomicBool::new(false);
static ACTIVE: AtomicBool = AtomicBool::new(false);

pub fn is_active() -> bool {
    ACTIVE.load(Ordering::Relaxed)
}

/// Set the system-wide PCM output volume, 0..100 (0 = silent, 100 = loudest).
/// This is a hardware mixer register, not per-clip — it affects whatever
/// plays next (and, on real AC97 hardware, changes take effect immediately
/// even on already-flowing audio). Returns false if no AC97 device is up.
pub fn set_volume(percent: u8) -> bool {
    let guard = AC97.lock();
    let Some(ac) = guard.as_ref() else {
        return false;
    };
    let p = percent.min(100) as u32;
    let atten = (PCM_VOL_MAX_ATTEN as u32 - (p * PCM_VOL_MAX_ATTEN as u32) / 100) as u16;
    let mute = if p == 0 { PCM_VOL_MUTE } else { 0 };
    // Same attenuation on both channels — no separate L/R balance control.
    let value = mute | (atten << 8) | atten;
    unsafe {
        outw(ac.nam + NAM_PCM_OUT_VOLUME, value);
    }
    true
}

// ── Port I/O helpers (this driver's own copy — see rtl8139.rs / framebuffer.rs
// for the same per-driver convention) ────────────────────────────────────────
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

fn pci_find() -> Option<(u8, u8, u8)> {
    for slot in 0u8..32 {
        let id = pci_read32(0, slot, 0, 0x00);
        let vendor = (id & 0xFFFF) as u16;
        let device = (id >> 16) as u16;
        if vendor == VENDOR_INTEL && device == DEVICE_AC97 {
            return Some((0, slot, 0));
        }
    }
    None
}

/// Probe and bring up the codec. Returns true on success. Idempotent.
pub fn init() -> bool {
    if INIT_DONE.swap(true, Ordering::AcqRel) {
        return is_active();
    }
    if init_inner() {
        true
    } else {
        crate::serial_println!("[ac97] not available — sounds will be silently skipped");
        false
    }
}

fn init_inner() -> bool {
    let Some((bus, slot, func)) = pci_find() else {
        crate::serial_println!("[ac97] no AC97 device found on PCI bus 0");
        return false;
    };

    // Enable I/O space (bit0) + bus mastering (bit2) — same bits rtl8139 sets.
    let cmd = pci_read32(bus, slot, func, 0x04);
    pci_write32(bus, slot, func, 0x04, cmd | 0x05);

    let bar0 = pci_read32(bus, slot, func, 0x10);
    let bar1 = pci_read32(bus, slot, func, 0x14);
    if bar0 & 0x1 == 0 || bar1 & 0x1 == 0 {
        crate::serial_println!("[ac97] BAR0/BAR1 are not I/O BARs — aborting");
        return false;
    }
    let nam = (bar0 & 0xFFFC) as u16;
    let nabm = (bar1 & 0xFFFC) as u16;

    unsafe {
        // Bring the codec out of cold reset, then wait for it to report ready.
        outl(nabm + GLOB_CNT, GLOB_CNT_COLD);
        let mut spins = 0u32;
        loop {
            if inl(nabm + GLOB_STA) & GLOB_STA_PCR != 0 {
                break;
            }
            spins += 1;
            if spins > 1_000_000 {
                crate::serial_println!("[ac97] codec never reported ready (no primary codec)");
                return false;
            }
        }

        // Unmute and set full volume (0 = least attenuation on AC97's
        // 0..31/63 attenuation scale, bit15 = mute — 0x0000 is "unmuted, max").
        outw(nam + NAM_MASTER_VOLUME, 0x0000);
        outw(nam + NAM_PCM_OUT_VOLUME, 0x0000);

        // Reset the PCM-out bus-master channel's registers and wait for the
        // self-clearing reset bit — microsecond-scale, safe to spin on.
        outb(nabm + PO_CR, CR_RR);
        let mut spins = 0u32;
        loop {
            if inb(nabm + PO_CR) & CR_RR == 0 {
                break;
            }
            spins += 1;
            if spins > 1_000_000 {
                crate::serial_println!("[ac97] PCM-out channel reset never completed");
                return false;
            }
        }
    }

    // Buffer descriptor list: 32 entries × 8 bytes = 256 bytes, one page.
    let Some((bdl_phys, bdl_virt)) = memory::alloc_dma32(1) else {
        crate::serial_println!("[ac97] failed to allocate the buffer descriptor list");
        return false;
    };

    *AC97.lock() = Some(Ac97 { nam, nabm, bdl_virt, bdl_phys, cur_buf: None });
    ACTIVE.store(true, Ordering::SeqCst);
    crate::serial_println!("[ac97] up: NAM={:#06x} NABM={:#06x} BDL @ phys {:#x}", nam, nabm, bdl_phys);
    true
}

/// Reconstruct the `PhysFrame` list for a (base, pages) DMA region so it can
/// be handed to `memory::free_frames`.
fn frames_of(base: u64, pages: usize) -> alloc::vec::Vec<PhysFrame> {
    (0..pages)
        .map(|i| PhysFrame::containing_address(PhysAddr::new(base + (i as u64) * 4096)))
        .collect()
}

/// Halt the PCM-out channel (if running) and wait for it to confirm halted.
/// This completes in microseconds — the controller finishes at most the one
/// sample transfer in flight, never the rest of the clip — so it's safe to
/// busy-spin on, unlike waiting for playback to finish. Returns whether the
/// halt was confirmed.
fn stop(ac: &Ac97) -> bool {
    unsafe {
        outb(ac.nabm + PO_CR, 0); // clear RPBM — halts after the in-flight transfer
        let mut spins = 0u32;
        while inw(ac.nabm + PO_SR) & SR_DCH == 0 {
            spins += 1;
            if spins > 1_000_000 {
                return false;
            }
        }
    }
    true
}

/// Play raw PCM (already validated as 48 kHz/16-bit/stereo — see
/// `mikro_audio::Pcm::is_ac97_native`). Stops whatever is currently playing
/// (if anything) and starts this clip. Returns immediately once the DMA is
/// kicked off — does NOT block for the clip's duration.
pub fn play(pcm: &[u8]) -> bool {
    if pcm.is_empty() {
        return false;
    }
    let mut guard = AC97.lock();
    let Some(ac) = guard.as_mut() else {
        return false;
    };

    // Halt whatever's currently playing before touching/freeing its buffer —
    // freeing DMA memory the controller might still be reading would corrupt
    // the heap or hand that physical memory to something else mid-transfer.
    let halted = stop(ac);
    if let Some((old_phys, old_pages)) = ac.cur_buf.take() {
        if halted {
            memory::free_frames(&frames_of(old_phys, old_pages));
        } else {
            // Unconfirmed halt: the codec may still be reading it. Leak the
            // buffer rather than let it be reallocated under live DMA.
            crate::serial_println!("[ac97] halt unconfirmed; leaking {} old buffer pages", old_pages);
        }
    }

    let pages = (pcm.len() + 0xFFF) / 0x1000;
    let Some((buf_phys, buf_virt)) = memory::alloc_dma32(pages) else {
        crate::serial_println!("[ac97] failed to allocate a {} KiB playback buffer", pcm.len() / 1024);
        return false;
    };
    unsafe {
        core::ptr::copy_nonoverlapping(pcm.as_ptr(), buf_virt as *mut u8, pcm.len());
    }
    ac.cur_buf = Some((buf_phys, pages));

    // Chunk the clip across BDL entries (each entry's length field is 16-bit,
    // counted in samples i.e. 16-bit words — see the AC97 spec). Our clips
    // are short enough to need only one entry in practice, but this handles
    // longer ones correctly too, up to the 32-entry hardware maximum.
    let total_samples = (pcm.len() / 2) as u32; // 2 bytes per 16-bit sample
    let mut remaining = total_samples;
    let mut sample_off = 0u32;
    let mut n_entries = 0usize;
    while remaining > 0 && n_entries < BDL_ENTRIES {
        let take = remaining.min(MAX_SAMPLES_PER_ENTRY);
        let entry_phys = buf_phys + (sample_off as u64) * 2;
        let entry = ac.bdl_virt + (n_entries as u64) * 8;
        unsafe {
            core::ptr::write_volatile(entry as *mut u32, entry_phys as u32);
            core::ptr::write_volatile((entry + 4) as *mut u16, take as u16);
            core::ptr::write_volatile((entry + 6) as *mut u16, 0); // no IOC/BUP — polled, not interrupt-driven
        }
        sample_off += take;
        remaining -= take;
        n_entries += 1;
    }
    if remaining > 0 {
        // Longer than 32 entries can address (~4 MiB) — truncate rather than
        // fail outright; a UI sound this long is already a misuse, and a
        // truncated clip is a far better failure mode than refusing to play
        // anything at all.
        crate::serial_println!("[ac97] clip truncated to {} BDL entries", BDL_ENTRIES);
    }

    unsafe {
        outl(ac.nabm + PO_BDBAR, ac.bdl_phys as u32);
        outb(ac.nabm + PO_LVI, (n_entries.max(1) - 1) as u8);
        outb(ac.nabm + PO_CR, CR_RPBM);
    }
    true
}
