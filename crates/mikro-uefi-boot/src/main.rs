//! MikroOS UEFI boot loader (x86_64 and aarch64).
//!
//! 1. Read `/MIKRO/BOOTSTATE` from the ESP it was loaded from and apply the
//!    A/B rules (`bootstate`).
//! 2. Boot menu: active slot, other slot, recovery (safe mode), firmware
//!    setup. Normally hidden behind a 3 s "press any key" prompt; shown at
//!    once (with a 3 s countdown) when the previous attempt of the active
//!    slot failed, and without countdown when a key is held at start.
//! 3. Load `/MIKRO/<slot>/KERNEL.ELF`, verify `KERNEL.SIG` (Ed25519 over the
//!    raw ELF, public key compiled in from `crates/kernel/keys`); on failure
//!    explain why, change nothing on disk, and fall back to the other slot.
//! 4. Measure the kernel (PCR 9) and command line (PCR 8) when a TPM is
//!    present (`tpm`).
//! 5. Build the `mikro_handoff::Handoff`, write BOOTSTATE back, exit boot
//!    services and enter the kernel (`x86` / `arm`).

#![no_std]
#![no_main]

extern crate alloc;

mod bootstate;
mod elf;
mod memmap;
mod tpm;
#[cfg(target_arch = "aarch64")]
mod arm;
#[cfg(target_arch = "x86_64")]
mod x86;

use alloc::format;
use alloc::string::{String, ToString};
use alloc::vec::Vec;
use core::time::Duration;

use mikro_handoff::{
    Framebuffer, Handoff, MemRegion, PixelFormat, ESP_BOOTSTATE, ESP_KERNEL, ESP_SIGNATURE, ESP_SLOT_DIRS,
    HANDOFF_MAGIC, HANDOFF_VERSION,
};
use uefi::boot::{self, AllocateType, MemoryType, OpenProtocolAttributes, OpenProtocolParams, ScopedProtocol};
use uefi::mem::memory_map::MemoryMap;
use uefi::prelude::*;
use uefi::proto::console::gop::{self, GraphicsOutput};
use uefi::proto::console::text::{Color, Key, ScanCode};
use uefi::proto::media::file::{Directory, File, FileAttribute, FileInfo, FileMode, RegularFile};
use uefi::proto::media::fs::SimpleFileSystem;
use uefi::runtime::{self, ResetType, VariableAttributes, VariableVendor};
use uefi::table::cfg::ConfigTableEntry;
use uefi::{cstr16, guid, print, println, CStr16, CString16, Guid};

use bootstate::{plan_default, plan_slot, slot_letter, BootState, Plan, SlotState};

static PUBKEY: &[u8; 32] = include_bytes!(concat!(env!("OUT_DIR"), "/kernel_ed25519.pub"));

const DTB_GUID: Guid = guid!("b1b621d5-f19c-41a5-830b-d9152c69aae0");
const MENU_TIMEOUT_S: u32 = 3;
const CMDLINE_FILE: &str = "\\MIKRO\\CMDLINE";

#[cfg(target_arch = "x86_64")]
const ARCH: &str = "x86_64";
#[cfg(target_arch = "aarch64")]
const ARCH: &str = "aarch64";

// ── ESP file access ─────────────────────────────────────────────────────────

struct Esp {
    _fs: ScopedProtocol<SimpleFileSystem>,
    root: Directory,
}

impl Esp {
    fn open() -> uefi::Result<Esp> {
        let mut fs = boot::get_image_file_system(boot::image_handle())?;
        let root = fs.open_volume()?;
        Ok(Esp { _fs: fs, root })
    }

    fn regular(&mut self, path: &str, mode: FileMode) -> Result<RegularFile, String> {
        let p = CString16::try_from(path).map_err(|_| "bad path".to_string())?;
        let h = self
            .root
            .open(&p, mode, FileAttribute::empty())
            .map_err(|e| format!("{}: {:?}", path, e.status()))?;
        h.into_regular_file().ok_or_else(|| format!("{}: is a directory", path))
    }

    fn size(f: &mut RegularFile) -> Result<usize, String> {
        let info = f.get_boxed_info::<FileInfo>().map_err(|e| format!("stat: {:?}", e.status()))?;
        Ok(info.file_size() as usize)
    }

    fn read(&mut self, path: &str, max: usize) -> Result<Vec<u8>, String> {
        let mut f = self.regular(path, FileMode::Read)?;
        let n = Self::size(&mut f)?;
        if n > max {
            return Err(format!("{}: {} bytes, larger than {}", path, n, max));
        }
        let mut v = alloc::vec![0u8; n];
        let got = f.read(&mut v).map_err(|e| format!("{}: read: {:?}", path, e.status()))?;
        v.truncate(got);
        Ok(v)
    }

    /// Read a whole file into fresh page-aligned pages of type `ty`.
    fn read_pages(&mut self, path: &str, ty: MemoryType) -> Result<&'static mut [u8], String> {
        let mut f = self.regular(path, FileMode::Read)?;
        let n = Self::size(&mut f)?;
        if n == 0 {
            return Err(format!("{}: empty file", path));
        }
        let pages = n.div_ceil(4096);
        let p = boot::allocate_pages(AllocateType::AnyPages, ty, pages)
            .map_err(|_| format!("{}: out of memory for {} bytes", path, n))?;
        let buf = unsafe { core::slice::from_raw_parts_mut(p.as_ptr(), n) };
        let mut off = 0;
        let mut err = None;
        while off < n {
            let chunk = (n - off).min(16 << 20);
            match f.read(&mut buf[off..off + chunk]) {
                Ok(0) => break,
                Ok(k) => off += k,
                Err(e) => {
                    err = Some(format!("{}: read: {:?}", path, e.status()));
                    break;
                }
            }
        }
        if err.is_none() && off != n {
            err = Some(format!("{}: short read ({} of {} bytes)", path, off, n));
        }
        if let Some(e) = err {
            unsafe {
                let _ = boot::free_pages(p, pages);
            }
            return Err(e);
        }
        Ok(buf)
    }

    /// Overwrite `path` in place (FAT has no atomic rename; the loader never
    /// truncates: a shorter text is padded with newlines, which the format
    /// ignores).
    fn write_in_place(&mut self, path: &str, data: &[u8]) -> Result<(), String> {
        let mut f = self.regular(path, FileMode::CreateReadWrite)?;
        let old = Self::size(&mut f).unwrap_or(0);
        let mut buf = data.to_vec();
        while buf.len() < old {
            buf.push(b'\n');
        }
        f.set_position(0).map_err(|e| format!("seek: {:?}", e.status()))?;
        f.write(&buf).map_err(|e| format!("{}: write: {:?}", path, e.status()))?;
        f.flush().map_err(|e| format!("{}: flush: {:?}", path, e.status()))?;
        Ok(())
    }
}

fn slot_path(slot: usize, file: &str) -> String {
    format!("{}\\{}", ESP_SLOT_DIRS[slot], file)
}

// ── Firmware queries ───────────────────────────────────────────────────────

fn var_bytes<'a>(name: &CStr16, buf: &'a mut [u8]) -> Option<&'a [u8]> {
    runtime::get_variable(name, &VariableVendor::GLOBAL_VARIABLE, buf).ok().map(|(d, _)| &*d)
}

fn secure_boot_enabled() -> bool {
    let mut b = [0u8; 1];
    matches!(var_bytes(cstr16!("SecureBoot"), &mut b), Some([1]))
}

fn var_u64(name: &CStr16) -> u64 {
    let mut b = [0u8; 8];
    var_bytes(name, &mut b).map_or(0, |d| {
        let mut v = [0u8; 8];
        let n = d.len().min(8);
        v[..n].copy_from_slice(&d[..n]);
        u64::from_le_bytes(v)
    })
}

/// Reboot into the firmware's setup UI (OsIndications BOOT_TO_FW_UI).
fn firmware_setup() -> String {
    const BOOT_TO_FW_UI: u64 = 1;
    if var_u64(cstr16!("OsIndicationsSupported")) & BOOT_TO_FW_UI == 0 {
        return "This firmware does not support booting to its setup UI.".to_string();
    }
    let v = var_u64(cstr16!("OsIndications")) | BOOT_TO_FW_UI;
    let attrs = VariableAttributes::NON_VOLATILE
        | VariableAttributes::BOOTSERVICE_ACCESS
        | VariableAttributes::RUNTIME_ACCESS;
    if let Err(e) =
        runtime::set_variable(cstr16!("OsIndications"), &VariableVendor::GLOBAL_VARIABLE, attrs, &v.to_le_bytes())
    {
        return format!("Setting OsIndications failed: {:?}", e.status());
    }
    println!("[uefi] OsIndications |= BOOT_TO_FW_UI; rebooting into firmware setup");
    runtime::reset(ResetType::COLD, Status::SUCCESS, None)
}

fn config_table(guid: &Guid) -> u64 {
    uefi::system::with_config_table(|t| t.iter().find(|e| e.guid == *guid).map_or(0, |e| e.address as u64))
}

fn framebuffer() -> Framebuffer {
    let none = Framebuffer { phys: 0, size: 0, width: 0, height: 0, stride: 0, format: PixelFormat::None };
    let Ok(h) = boot::get_handle_for_protocol::<GraphicsOutput>() else { return none };
    // Non-exclusive: the console keeps drawing on it.
    let Ok(mut g) = (unsafe {
        boot::open_protocol::<GraphicsOutput>(
            OpenProtocolParams { handle: h, agent: boot::image_handle(), controller: None },
            OpenProtocolAttributes::GetProtocol,
        )
    }) else {
        return none;
    };
    let info = g.current_mode_info();
    let (w, hgt) = info.resolution();
    let format = match info.pixel_format() {
        gop::PixelFormat::Bgr => PixelFormat::Xrgb8888,
        gop::PixelFormat::Rgb => PixelFormat::Xbgr8888,
        _ => PixelFormat::None,
    };
    let (phys, size) = if format == PixelFormat::None {
        (0, 0)
    } else {
        let mut fb = g.frame_buffer();
        (fb.as_mut_ptr() as u64, fb.size() as u64)
    };
    Framebuffer { phys, size, width: w as u32, height: hgt as u32, stride: info.stride() as u32, format }
}

// ── Console / menu ─────────────────────────────────────────────────────────

fn read_key() -> Option<Key> {
    uefi::system::with_stdin(|i| i.read_key().ok().flatten())
}

fn drain_keys() -> bool {
    let mut any = false;
    while read_key().is_some() {
        any = true;
    }
    any
}

fn set_color(fg: Color, bg: Color) {
    uefi::system::with_stdout(|o| {
        let _ = o.set_color(fg, bg);
    });
}

fn clear() {
    uefi::system::with_stdout(|o| {
        let _ = o.clear();
    });
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Choice {
    Default,
    Other,
    Recovery,
    Firmware,
}

const CHOICES: [Choice; 4] = [Choice::Default, Choice::Other, Choice::Recovery, Choice::Firmware];

struct Menu<'a> {
    labels: [String; 4],
    header: &'a [String],
}

impl Menu<'_> {
    fn draw(&self, sel: usize, countdown: Option<u32>) {
        clear();
        set_color(Color::White, Color::Black);
        println!("MikroOS boot manager ({})", ARCH);
        println!();
        set_color(Color::LightGray, Color::Black);
        for l in self.header {
            println!("  {}", l);
        }
        println!();
        for (i, l) in self.labels.iter().enumerate() {
            if i == sel {
                set_color(Color::Black, Color::LightGray);
                println!(" > {}. {:<60}", i + 1, l);
                set_color(Color::LightGray, Color::Black);
            } else {
                println!("   {}. {}", i + 1, l);
            }
        }
        println!();
        match countdown {
            Some(s) => println!("  Booting entry {} in {} s. Up/Down or 1-4, Enter to choose.", sel + 1, s),
            None => println!("  Up/Down or 1-4, Enter to boot."),
        }
    }

    /// Returns the chosen entry. With `countdown`, the default `sel` boots
    /// when it expires; any key stops it.
    fn run(&self, mut sel: usize, mut countdown: Option<u32>) -> usize {
        self.draw(sel, countdown);
        let mut ticks = 0u32;
        loop {
            if let Some(k) = read_key() {
                countdown = None;
                match k {
                    Key::Special(ScanCode::UP) => sel = (sel + 3) % 4,
                    Key::Special(ScanCode::DOWN) => sel = (sel + 1) % 4,
                    Key::Printable(c) => {
                        let c = u16::from(c);
                        if c == 13 || c == 10 {
                            println!("[uefi] menu: entry {} chosen", sel + 1);
                            return sel;
                        }
                        if (b'1' as u16..=b'4' as u16).contains(&c) {
                            sel = (c - b'1' as u16) as usize;
                        }
                    }
                    _ => {}
                }
                self.draw(sel, countdown);
                continue;
            }
            boot::stall(Duration::from_millis(50));
            if let Some(s) = countdown {
                ticks += 1;
                if ticks == 20 {
                    ticks = 0;
                    if s <= 1 {
                        println!("[uefi] menu: timeout, entry {}", sel + 1);
                        return sel;
                    }
                    countdown = Some(s - 1);
                    self.draw(sel, countdown);
                }
            }
        }
    }
}

/// The hidden phase: "press any key" for `secs`. True if a key was pressed.
fn wait_for_key(secs: u32, what: &str) -> bool {
    for s in (1..=secs).rev() {
        print!("\r[uefi] Booting {} in {} s - press any key for the boot menu ", what, s);
        for _ in 0..20 {
            if drain_keys() {
                println!();
                return true;
            }
            boot::stall(Duration::from_millis(50));
        }
    }
    println!();
    false
}

// ── Kernel load + verify ───────────────────────────────────────────────────

struct Kernel {
    file: &'static mut [u8],
    sha256: [u8; 32],
}

/// x86 maps the ELF file in place, so it is the kernel image; aarch64
/// copies segments out of it.
#[cfg(target_arch = "x86_64")]
const FILE_MEM: MemoryType = memmap::MT_KERNEL;
#[cfg(target_arch = "aarch64")]
const FILE_MEM: MemoryType = MemoryType::LOADER_DATA;

fn load_verified(esp: &mut Esp, slot: usize) -> Result<Kernel, String> {
    let sig_path = slot_path(slot, ESP_SIGNATURE);
    let elf_path = slot_path(slot, ESP_KERNEL);
    let sig = esp.read(&sig_path, 4096).map_err(|e| format!("no signature ({})", e))?;
    let sig: [u8; 64] = sig
        .as_slice()
        .try_into()
        .map_err(|_| format!("{} is {} bytes, expected a 64-byte Ed25519 signature", sig_path, sig.len()))?;
    println!("[uefi] loading {} ...", elf_path);
    let file = esp.read_pages(&elf_path, FILE_MEM)?;
    println!("[uefi] {} bytes read; verifying the Ed25519 signature ...", file.len());
    if !mikro_crypto::ed25519_verify(PUBKEY, file, &sig) {
        let pages = file.len().div_ceil(4096);
        unsafe {
            let _ = boot::free_pages(core::ptr::NonNull::new(file.as_mut_ptr()).unwrap(), pages);
        }
        return Err(format!(
            "signature check FAILED: {} does not match {} (modified, or signed with another key)",
            sig_path, elf_path
        ));
    }
    let sha256 = mikro_crypto::sha256(file);
    println!("[uefi] signature OK; kernel SHA-256 {}", tpm::hex(&sha256));
    Ok(Kernel { file, sha256 })
}

// ── Boot ───────────────────────────────────────────────────────────────────

fn alloc_loader_pages(pages: usize) -> Result<u64, String> {
    // aarch64: keep the handoff data inside the first GiB of RAM, which the
    // kernel's boot page tables map before it knows anything else.
    #[cfg(target_arch = "aarch64")]
    if let Ok(p) = boot::allocate_pages(AllocateType::MaxAddress(0x7fff_ffff), memmap::MT_LOADER, pages) {
        return Ok(p.as_ptr() as u64);
    }
    boot::allocate_pages(AllocateType::AnyPages, memmap::MT_LOADER, pages)
        .map(|p| p.as_ptr() as u64)
        .map_err(|_| "out of memory for the handoff".to_string())
}

/// Only returns on failure (the reason).
fn boot_kernel(esp: &mut Esp, state_bytes: Option<&[u8]>, plan: &Plan, k: Kernel, secure_boot: bool) -> String {
    // Command line: optional \MIKRO\CMDLINE on the ESP.
    let mut cmdline = [0u8; 256];
    if let Ok(c) = esp.read(CMDLINE_FILE, 4096) {
        let s = core::str::from_utf8(&c).unwrap_or("").trim();
        let n = s.len().min(255);
        cmdline[..n].copy_from_slice(&s.as_bytes()[..n]);
    }
    let cmd_len = cmdline.iter().position(|&b| b == 0).unwrap_or(255);

    // Measured boot.
    let mut measured = false;
    if let Some(mut t) = tpm::Tpm::open() {
        let before9 = t.read_pcr_sha256(tpm::PCR_KERNEL);
        let before8 = t.read_pcr_sha256(tpm::PCR_CMDLINE);
        let desc = format!("MikroOS kernel slot {}\0", slot_letter(plan.slot));
        measured = t.measure(tpm::PCR_KERNEL, k.file, desc.as_bytes());
        let _ = t.measure(tpm::PCR_CMDLINE, &cmdline[..cmd_len], &cmdline[..cmd_len + 1]);
        let after9 = t.read_pcr_sha256(tpm::PCR_KERNEL);
        let after8 = t.read_pcr_sha256(tpm::PCR_CMDLINE);
        if let (Some(b), Some(a)) = (before9, after9) {
            let mut cat = [0u8; 64];
            cat[..32].copy_from_slice(&b);
            cat[32..].copy_from_slice(&k.sha256);
            let expect = mikro_crypto::sha256(&cat);
            println!("[uefi] TPM PCR9 before {}", tpm::hex(&b));
            println!(
                "[uefi] TPM PCR9 after  {} ({})",
                tpm::hex(&a),
                if a == expect { "= SHA256(before || SHA256(kernel)): measurement verified" } else { "UNEXPECTED" }
            );
        }
        if let (Some(b), Some(a)) = (before8, after8) {
            println!("[uefi] TPM PCR8 before {}", tpm::hex(&b));
            println!("[uefi] TPM PCR8 after  {}", tpm::hex(&a));
        }
    } else {
        println!("[uefi] no TPM 2.0 (EFI_TCG2_PROTOCOL): kernel not measured");
    }

    #[cfg(target_arch = "x86_64")]
    let prepared = {
        if x86::la57_enabled() {
            return "the firmware runs with 5-level paging (CR4.LA57); the kernel needs 4-level".to_string();
        }
        let max = boot::memory_map(MemoryType::LOADER_DATA).map(|m| memmap::max_phys(&m)).unwrap_or(1 << 32);
        match x86::prepare(k.file, max) {
            Ok(p) => p,
            Err(e) => return format!("cannot map the kernel: {}", e),
        }
    };
    #[cfg(target_arch = "aarch64")]
    let prepared = match arm::prepare(k.file) {
        Ok(p) => p,
        Err(e) => return format!("cannot load the kernel: {}", e),
    };

    // Handoff + room for the memory map (+ DTB copy on aarch64).
    let entries = boot::memory_map(MemoryType::LOADER_DATA).map(|m| m.len()).unwrap_or(256) + 64;
    let map_pages = (entries * core::mem::size_of::<MemRegion>()).div_ceil(4096);
    let base = match alloc_loader_pages(1 + map_pages) {
        Ok(b) => b,
        Err(e) => return e,
    };
    let handoff_phys = base;
    let memmap_phys = base + 4096;
    let memmap_cap = map_pages * 4096 / core::mem::size_of::<MemRegion>();

    let mut dtb = 0u64;
    #[allow(unused_assignments)]
    let mut dtb_len = 0usize;
    let dtb_fw = config_table(&DTB_GUID);
    if dtb_fw != 0 {
        let hdr = unsafe { core::slice::from_raw_parts(dtb_fw as *const u8, 8) };
        if hdr[..4] == [0xd0, 0x0d, 0xfe, 0xed] {
            dtb_len = u32::from_be_bytes(hdr[4..8].try_into().unwrap()) as usize;
            if let Ok(p) = alloc_loader_pages(dtb_len.div_ceil(4096)) {
                unsafe { core::ptr::copy_nonoverlapping(dtb_fw as *const u8, p as *mut u8, dtb_len) };
                dtb = p;
            }
        }
    }
    let rsdp = match config_table(&ConfigTableEntry::ACPI2_GUID) {
        0 => config_table(&ConfigTableEntry::ACPI_GUID),
        a => a,
    };
    let h = Handoff {
        magic: HANDOFF_MAGIC,
        version: HANDOFF_VERSION,
        size: core::mem::size_of::<Handoff>() as u32,
        memmap: memmap_phys,
        memmap_len: 0,
        rsdp,
        dtb,
        smbios: config_table(&ConfigTableEntry::SMBIOS3_GUID),
        efi_system_table: uefi::table::system_table_raw().map_or(0, |p| p.as_ptr() as u64),
        fb: framebuffer(),
        cmdline,
        boot_slot: slot_letter(plan.slot) as u8,
        recovery: plan.recovery as u8,
        secure_boot: secure_boot as u8,
        tpm_measured: measured as u8,
        kernel_verified: 1,
        _pad: [0; 3],
        kernel_sha256: k.sha256,
    };
    unsafe { (handoff_phys as *mut Handoff).write(h) };
    println!(
        "[uefi] handoff: slot={} recovery={} secure_boot={} tpm_measured={} rsdp={:#x} dtb={:#x} smbios={:#x} fb={}x{}@{:#x} cmdline=\"{}\"",
        slot_letter(plan.slot),
        plan.recovery as u8,
        secure_boot as u8,
        measured as u8,
        rsdp,
        dtb,
        h.smbios,
        h.fb.width,
        h.fb.height,
        h.fb.phys,
        core::str::from_utf8(&cmdline[..cmd_len]).unwrap_or("")
    );

    // A/B bookkeeping is written BEFORE the kernel runs.
    let new_bytes = plan.new_state.serialize();
    if state_bytes.map_or(true, |old| old != new_bytes.as_slice()) {
        match esp.write_in_place(ESP_BOOTSTATE, &new_bytes) {
            Ok(()) => println!("[uefi] BOOTSTATE written: {}", summary(&plan.new_state)),
            Err(e) => println!("[uefi] WARNING: could not write BOOTSTATE: {}", e),
        }
    }
    println!("[uefi] exiting boot services; entering the kernel at {:#x}", prepared.entry);

    let mmap = unsafe { boot::exit_boot_services(None) };
    #[cfg(target_arch = "x86_64")]
    unsafe {
        core::arch::asm!("cli");
    }
    let raw = memmap::sorted_raw(&mmap);
    let out = unsafe { core::slice::from_raw_parts_mut(memmap_phys as *mut MemRegion, memmap_cap) };
    let n = memmap::build_handoff_map(raw, out);
    unsafe { (*(handoff_phys as *mut Handoff)).memmap_len = n as u64 };

    #[cfg(target_arch = "x86_64")]
    unsafe {
        let bi = bootloader::BootInfo::new(memmap::bootinfo::build(raw), prepared.tls, 0, prepared.phys_offset);
        x86::enter(&prepared, bi, handoff_phys)
    }
    #[cfg(target_arch = "aarch64")]
    unsafe {
        arm::clean_range(prepared.image_start, prepared.image_end);
        arm::clean_range(base, memmap_phys + (map_pages * 4096) as u64);
        if dtb != 0 {
            arm::clean_range(dtb, dtb + dtb_len as u64);
        }
        arm::enter(prepared.entry, handoff_phys)
    }
}

fn summary(st: &BootState) -> String {
    format!(
        "active={} tries={} state_A={} state_B={} recovery={}",
        slot_letter(st.active),
        st.tries,
        st.state[0].as_str(),
        st.state[1].as_str(),
        st.recovery as u8
    )
}

#[entry]
fn main() -> Status {
    let _ = boot::set_watchdog_timer(0, 0x10000, None);
    // A key held while the firmware hands over opens the menu.
    let key_held = drain_keys();
    println!(
        "[uefi] MikroOS UEFI loader ({}), firmware {} rev {:#x}",
        ARCH,
        uefi::system::firmware_vendor(),
        uefi::system::firmware_revision()
    );

    let mut esp = match Esp::open() {
        Ok(e) => e,
        Err(e) => {
            println!("[uefi] cannot open the boot volume: {:?}", e.status());
            boot::stall(Duration::from_secs(10));
            return e.status();
        }
    };
    let state_bytes = esp.read(ESP_BOOTSTATE, 4096).ok();
    let state = match &state_bytes {
        Some(b) => BootState::parse(b),
        None => {
            println!("[uefi] no {}; assuming active=A state_A=good", ESP_BOOTSTATE);
            BootState::default_state()
        }
    };
    let secure_boot = secure_boot_enabled();
    println!("[uefi] BOOTSTATE: {}", summary(&state));
    println!("[uefi] Secure Boot: {}", if secure_boot { "enabled" } else { "disabled" });

    let mut failed: [Option<String>; 2] = [None, None];
    let mut messages: Vec<String> = Vec::new();
    let first = plan_default(&state, false);
    for n in &first.notes {
        println!("[uefi] {}", n);
    }
    let mut show_menu = key_held || first.prev_failed;
    let mut countdown = if key_held { None } else { Some(MENU_TIMEOUT_S) };
    if first.prev_failed {
        messages.push(format!("The previous boot of slot {} did not complete.", slot_letter(state.active)));
    }
    if key_held {
        println!("[uefi] key held at start: boot menu");
    }

    loop {
        let dplan = plan_default(&state, false);
        let other = 1 - dplan.slot;
        let other_ok = state.state[other] != SlotState::Empty && failed[other].is_none();
        let choice = if !show_menu {
            if wait_for_key(MENU_TIMEOUT_S, &format!("MikroOS slot {}", slot_letter(dplan.slot))) {
                show_menu = true;
                countdown = None;
                continue;
            }
            Choice::Default
        } else {
            let mut header: Vec<String> = Vec::new();
            header.push(format!("Boot state: {}", summary(&state)));
            header.push(format!(
                "Secure Boot {}; kernel signatures checked (key {}...)",
                if secure_boot { "on" } else { "off" },
                tpm::hex(&PUBKEY[..4])
            ));
            for n in dplan.notes.iter().chain(messages.iter()) {
                header.push(n.clone());
            }
            for (s, f) in failed.iter().enumerate() {
                if let Some(f) = f {
                    header.push(format!("Slot {} refused: {}", slot_letter(s), f));
                }
            }
            let tag = |s: usize| if failed[s].is_some() { " - REFUSED" } else { "" };
            let menu = Menu {
                labels: [
                    format!("MikroOS (slot {}, {}){}", slot_letter(dplan.slot), state.state[dplan.slot].as_str(), tag(dplan.slot)),
                    format!("MikroOS (slot {}, {}){}", slot_letter(other), state.state[other].as_str(), tag(other)),
                    format!("Recovery mode (slot {}, safe mode)", slot_letter(dplan.slot)),
                    "Firmware setup".to_string(),
                ],
                header: &header,
            };
            let mut sel = 0;
            let mut cd = countdown;
            if failed[dplan.slot].is_some() {
                if other_ok {
                    sel = 1;
                } else {
                    cd = None;
                }
            }
            CHOICES[menu.run(sel, cd)]
        };
        let plan = match choice {
            Choice::Default => dplan,
            Choice::Other => plan_slot(&state, other),
            Choice::Recovery => plan_default(&state, true),
            Choice::Firmware => {
                messages.push(firmware_setup());
                show_menu = true;
                countdown = None;
                continue;
            }
        };
        println!(
            "[uefi] booting slot {}{}",
            slot_letter(plan.slot),
            if plan.recovery { " in recovery (safe) mode" } else { "" }
        );
        let err = match load_verified(&mut esp, plan.slot) {
            Ok(k) => boot_kernel(&mut esp, state_bytes.as_deref(), &plan, k, secure_boot),
            Err(e) => e,
        };
        println!("[uefi] slot {} REFUSED: {}", slot_letter(plan.slot), err);
        failed[plan.slot] = Some(err);
        show_menu = true;
        // Fall back to the other slot automatically unless it failed too.
        countdown = Some(MENU_TIMEOUT_S);
        boot::stall(Duration::from_secs(2));
    }
}
