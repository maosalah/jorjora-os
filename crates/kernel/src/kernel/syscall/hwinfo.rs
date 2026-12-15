//! Hardware / system information syscalls (350-356) for the System
//! Information app: `hw_cpu`, `hw_pci`, `hw_usb`, `hw_firmware`,
//! `hw_kernel`, `hw_devices`, `hw_net`.
//!
//! All read-only snapshots, ungated: they expose what any OS's "About" or
//! `lspci`/`lsusb`/`/proc/cpuinfo` shows an ordinary user — identities,
//! feature bits and counts. Deliberately NOT exposed: physical addresses
//! (PCI BARs, ACPI table locations, the framebuffer base, the recorded
//! KASLR candidate offset), the stack-canary value, and anything about
//! other users' processes. Every reply is a fixed-size `#[repr(C)]` record
//! (see `mikro_abi::Hw*`) copied out through the validated user-copy
//! helpers; list calls clamp to the caller's `max` and to a hard cap.

use alloc::vec::Vec;

use mikro_abi::{
    HwAcpiTable, HwCpuInfo, HwDevicesInfo, HwFirmwareInfo, HwKernelInfo, HwNetIf, HwPciDev, HwUsbDev,
    HW_ACPI_FADT, HW_ACPI_HPET, HW_ACPI_MAX_TABLES, HW_ACPI_PCAT_COMPAT, HW_ACPI_RESET_REG, HW_ACPI_S5,
    HW_ACPI_XSDT, HW_AUDIO_AC97, HW_AUDIO_NONE, HW_DISPLAY_BGA, HW_DISPLAY_NONE, HW_DISPLAY_VIRTIO_GPU,
    HW_SEC_ASLR, HW_SEC_EXEC_SIG, HW_SEC_NX, HW_SEC_RDRAND, HW_SEC_RDSEED, HW_SEC_SECCOMP, HW_SEC_SMAP,
    HW_SEC_SMEP, HW_SEC_STACK_CANARY, HW_SEC_UMIP, HW_SEC_WP,
};

use crate::kernel::scheduler::ProcessId;

use super::abi::SyscallResult;
use super::copy::{copy_object_to_user, copy_to_user};

/// Hard caps on list replies (the PCI bus can't plausibly hold more on the
/// machines this kernel drives; the caller's `max` clamps further).
const MAX_PCI: usize = 256;
const MAX_USB: usize = 32;
const MAX_NET: usize = 16;

fn put_str(dst: &mut [u8], s: &[u8]) {
    dst.iter_mut().for_each(|b| *b = 0);
    let n = s.len().min(dst.len().saturating_sub(1));
    dst[..n].copy_from_slice(&s[..n]);
}

/// Copy `recs` (clamped to `max`) to `buf`; `buf == 0` / `max == 0` → total.
fn copy_list<T: Copy>(pid: ProcessId, buf: u64, max: u64, recs: &[T]) -> SyscallResult {
    if buf == 0 || max == 0 {
        return Ok(recs.len() as i64);
    }
    let n = recs.len().min(max as usize);
    // SAFETY: `T` is a plain `#[repr(C)]` ABI record (no padding-sensitive
    // invariants; every record is built from a zeroed value).
    let bytes = unsafe { core::slice::from_raw_parts(recs.as_ptr() as *const u8, n * core::mem::size_of::<T>()) };
    copy_to_user(pid, buf, bytes)?;
    Ok(n as i64)
}

// ── CPU ──────────────────────────────────────────────────────────────────────

/// aarch64 has no CPUID; every leaf reads as zero (no vendor/feature data).
#[cfg(target_arch = "aarch64")]
fn cpuid(_leaf: u32, _sub: u32) -> (u32, u32, u32, u32) {
    (0, 0, 0, 0)
}

#[cfg(target_arch = "x86_64")]
fn cpuid(leaf: u32, sub: u32) -> (u32, u32, u32, u32) {
    // CPUID is available on every x86_64 CPU.
    let r = core::arch::x86_64::__cpuid_count(leaf, sub);
    (r.eax, r.ebx, r.ecx, r.edx)
}

fn regs_bytes(out: &mut [u8], regs: &[u32]) {
    for (i, r) in regs.iter().enumerate() {
        out[i * 4..i * 4 + 4].copy_from_slice(&r.to_le_bytes());
    }
}

pub(super) fn sys_hw_cpu(pid: ProcessId, out_ptr: u64) -> SyscallResult {
    let mut c = HwCpuInfo::zeroed();
    let (max, b, cx, d) = cpuid(0, 0);
    c.max_leaf = max;
    regs_bytes(&mut c.vendor[..12], &[b, d, cx]);
    if max >= 1 {
        let (a, _b, ecx, edx) = cpuid(1, 0);
        let base_fam = (a >> 8) & 0xF;
        let base_model = (a >> 4) & 0xF;
        c.stepping = a & 0xF;
        c.family = if base_fam == 0xF { base_fam + ((a >> 20) & 0xFF) } else { base_fam };
        c.model = if base_fam == 0x6 || base_fam == 0xF { base_model | (((a >> 16) & 0xF) << 4) } else { base_model };
        c.leaf1_ecx = ecx;
        c.leaf1_edx = edx;
        if ecx & (1 << 31) != 0 {
            let (_a, hb, hc, hd) = cpuid(0x4000_0000, 0);
            regs_bytes(&mut c.hypervisor[..12], &[hb, hc, hd]);
            // Keep only printable characters (the field is shown verbatim).
            for ch in c.hypervisor.iter_mut() {
                if !(0x20..0x7F).contains(ch) {
                    *ch = 0;
                }
            }
        }
    }
    if max >= 7 {
        let (_a, b7, c7, d7) = cpuid(7, 0);
        c.leaf7_ebx = b7;
        c.leaf7_ecx = c7;
        c.leaf7_edx = d7;
    }
    let (ext_max, ..) = cpuid(0x8000_0000, 0);
    if ext_max >= 0x8000_0000 && ext_max < 0x8000_00FF {
        c.max_ext_leaf = ext_max;
    }
    let ext = c.max_ext_leaf;
    if ext >= 0x8000_0001 {
        let (_a, _b, ecx, edx) = cpuid(0x8000_0001, 0);
        c.ext1_ecx = ecx;
        c.ext1_edx = edx;
    }
    if ext >= 0x8000_0004 {
        let mut raw = [0u8; 48];
        for (k, leaf) in (0x8000_0002u32..=0x8000_0004).enumerate() {
            let (a, b, cc, dd) = cpuid(leaf, 0);
            regs_bytes(&mut raw[k * 16..k * 16 + 16], &[a, b, cc, dd]);
        }
        let start = raw.iter().position(|&ch| ch != b' ').unwrap_or(0);
        let end = raw.iter().position(|&ch| ch == 0).unwrap_or(raw.len()).max(start);
        let mut tmp = [0u8; 48];
        let mut n = 0;
        for &ch in &raw[start..end] {
            tmp[n] = if (0x20..0x7F).contains(&ch) { ch } else { b'?' };
            n += 1;
        }
        while n > 0 && tmp[n - 1] == b' ' {
            n -= 1;
        }
        put_str(&mut c.brand, &tmp[..n]);
    }
    if ext >= 0x8000_0008 {
        let (a, ..) = cpuid(0x8000_0008, 0);
        c.phys_bits = a as u8;
        c.virt_bits = (a >> 8) as u8;
    }
    // Caches: deterministic cache parameters (leaf 4 on Intel, 0x8000_001D on
    // AMD with TOPOEXT), else the legacy AMD 0x8000_0005/6 descriptors.
    let amd = &c.vendor[..12] == b"AuthenticAMD" || &c.vendor[..12] == b"HygonGenuine";
    let det_leaf = if !amd && max >= 4 {
        Some(4)
    } else if amd && ext >= 0x8000_001D && c.ext1_ecx & (1 << 22) != 0 {
        Some(0x8000_001D)
    } else {
        None
    };
    if let Some(leaf) = det_leaf {
        for sub in 0..8 {
            let (a, b, cc, _d) = cpuid(leaf, sub);
            let kind = a & 0x1F;
            if kind == 0 {
                break;
            }
            let level = (a >> 5) & 0x7;
            let ways = ((b >> 22) & 0x3FF) + 1;
            let parts = ((b >> 12) & 0x3FF) + 1;
            let line = (b & 0xFFF) + 1;
            let sets = cc + 1;
            let kb = ((ways as u64 * parts as u64 * line as u64 * sets as u64) / 1024) as u32;
            match (level, kind) {
                (1, 1) => c.l1d_kb = kb,
                (1, 2) => c.l1i_kb = kb,
                (2, _) => c.l2_kb = kb,
                (3, _) => c.l3_kb = kb,
                _ => {}
            }
        }
    }
    if c.l1d_kb == 0 && ext >= 0x8000_0005 {
        let (_a, _b, cc, dd) = cpuid(0x8000_0005, 0);
        c.l1d_kb = cc >> 24;
        c.l1i_kb = dd >> 24;
    }
    if c.l2_kb == 0 && ext >= 0x8000_0006 {
        let (_a, _b, cc, dd) = cpuid(0x8000_0006, 0);
        c.l2_kb = cc >> 16;
        if c.l3_kb == 0 {
            c.l3_kb = (dd >> 18) * 512;
        }
    }
    c.logical_cpus = crate::kernel::smp::cpu_count().max(1);
    c.tsc_hz = crate::kernel::timer::tsc_hz();
    copy_object_to_user(pid, out_ptr, &c)?;
    Ok(0)
}

// ── PCI ──────────────────────────────────────────────────────────────────────

/// Which kernel driver (if any) runs a PCI function. Drivers keep no common
/// binding record, so this mirrors their probe rules and checks they came up.
fn pci_driver(d: &crate::drivers::pci::PciDevice, disks: &[alloc::string::String]) -> &'static str {
    use crate::drivers::{ac97, framebuffer, virtio_gpu, xhci};
    let has = |p: &str| disks.iter().any(|n| n.starts_with(p));
    match (d.class, d.subclass, d.prog_if) {
        (0x0C, 0x03, 0x30) if xhci::is_active() => return "xhci",
        (0x01, 0x06, _) if has("sata") => return "ahci",
        (0x01, 0x08, _) if has("nvme") => return "nvme",
        (0x01, 0x01, _) if has("ata") => return "ata",
        (0x04, 0x01, _) if ac97::is_active() => return "ac97",
        _ => {}
    }
    match (d.vendor, d.device) {
        (0x1AF4, 0x1001) | (0x1AF4, 0x1042) if has("vd") => "virtio-blk",
        (0x1AF4, 0x1050) if virtio_gpu::is_active() => "virtio-gpu",
        (0x1234, 0x1111) if framebuffer::is_active() && !virtio_gpu::is_active() => "bga",
        (0x10EC, 0x8139) if crate::drivers::rtl8139::is_up() => "rtl8139",
        _ => "",
    }
}

pub(super) fn sys_hw_pci(pid: ProcessId, buf: u64, max: u64) -> SyscallResult {
    let devs = crate::drivers::pci::devices();
    let disks: Vec<alloc::string::String> =
        crate::drivers::blockdev::devices().iter().map(|d| alloc::string::String::from(d.name())).collect();
    let mut out: Vec<HwPciDev> = Vec::with_capacity(devs.len().min(MAX_PCI));
    for d in devs.iter().take(MAX_PCI) {
        let mut r = HwPciDev::zeroed();
        r.bus = d.bus;
        r.dev = d.dev;
        r.func = d.func;
        r.class = d.class;
        r.subclass = d.subclass;
        r.prog_if = d.prog_if;
        r.revision = d.revision;
        r.irq_line = d.irq_line;
        r.vendor = d.vendor;
        r.device = d.device;
        if d.header_type == 0 {
            let sub = d.read32(0x2C);
            r.sub_vendor = sub as u16;
            r.sub_device = (sub >> 16) as u16;
        }
        put_str(&mut r.driver, pci_driver(d, &disks).as_bytes());
        out.push(r);
    }
    copy_list(pid, buf, max, &out)
}

// ── USB ──────────────────────────────────────────────────────────────────────

pub(super) fn sys_hw_usb(pid: ProcessId, buf: u64, max: u64) -> SyscallResult {
    let mut devs: Vec<HwUsbDev> = crate::drivers::xhci::usb_devices();
    devs.truncate(MAX_USB);
    devs.sort_by_key(|d| d.port);
    copy_list(pid, buf, max, &devs)
}

// ── Firmware (ACPI) ──────────────────────────────────────────────────────────

pub(super) fn sys_hw_firmware(pid: ProcessId, out_ptr: u64) -> SyscallResult {
    let mut f = HwFirmwareInfo::zeroed();
    if let Some(i) = crate::kernel::acpi::info().filter(|i| i.rsdp_phys != 0) {
        f.acpi = 1;
        f.rsdp_revision = i.rsdp_revision as u32;
        f.oem_id[..6].copy_from_slice(&i.oem_id);
        for ch in f.oem_id.iter_mut() {
            if !(0x20..0x7F).contains(ch) {
                *ch = 0;
            }
        }
        let mut flags = 0;
        if i.uses_xsdt { flags |= HW_ACPI_XSDT; }
        if i.fadt.is_some() { flags |= HW_ACPI_FADT; }
        if i.s5.is_some() { flags |= HW_ACPI_S5; }
        if i.hpet_address.is_some() { flags |= HW_ACPI_HPET; }
        if i.fadt.map_or(false, |x| x.reset_supported) { flags |= HW_ACPI_RESET_REG; }
        if i.pcat_compat { flags |= HW_ACPI_PCAT_COMPAT; }
        f.flags = flags;
        f.cpus = i.lapics.iter().filter(|l| l.usable()).count() as u32;
        f.ioapics = i.ioapics.len() as u32;
        f.overrides = i.isos.len() as u32;
        f.sci_irq = i.fadt.map_or(0, |x| x.sci_int as u32);
        f.table_count = i.tables.len().min(HW_ACPI_MAX_TABLES) as u32;
        for (dst, t) in f.tables.iter_mut().zip(i.tables.iter()) {
            *dst = HwAcpiTable {
                signature: t.signature,
                length: t.len,
                revision: t.revision,
                checksum_ok: t.checksum_ok as u8,
                _pad: [0; 2],
            };
        }
    }
    copy_object_to_user(pid, out_ptr, &f)?;
    Ok(0)
}

// ── Kernel ───────────────────────────────────────────────────────────────────

#[cfg(target_arch = "x86_64")]
fn read_cr0() -> u64 {
    let v: u64;
    // SAFETY: reading a control register in ring 0 has no side effects.
    unsafe { core::arch::asm!("mov {}, cr0", out(reg) v, options(nomem, nostack, preserves_flags)) };
    v
}

#[cfg(target_arch = "x86_64")]
fn read_cr4() -> u64 {
    let v: u64;
    // SAFETY: as above.
    unsafe { core::arch::asm!("mov {}, cr4", out(reg) v, options(nomem, nostack, preserves_flags)) };
    v
}

/// aarch64: the protections the CR0/CR4 bits stand for (see the `x86_64` shim).
#[cfg(target_arch = "aarch64")]
fn read_cr0() -> u64 {
    x86_64::registers::control::Cr0::read_raw()
}

#[cfg(target_arch = "aarch64")]
fn read_cr4() -> u64 {
    x86_64::registers::control::Cr4::read_raw()
}

fn read_efer() -> u64 {
    // SAFETY: IA32_EFER exists on every x86_64 CPU; reading it is harmless.
    unsafe { x86_64::registers::model_specific::Msr::new(0xC000_0080).read() }
}

/// Protections in force on this CPU / in this kernel right now.
fn security_bits() -> u64 {
    let mut s = 0;
    if read_efer() & (1 << 11) != 0 { s |= HW_SEC_NX; }
    if read_cr0() & (1 << 16) != 0 { s |= HW_SEC_WP; }
    let cr4 = read_cr4();
    if cr4 & (1 << 20) != 0 { s |= HW_SEC_SMEP; }
    if cr4 & (1 << 21) != 0 { s |= HW_SEC_SMAP; }
    if cr4 & (1 << 11) != 0 { s |= HW_SEC_UMIP; }
    // KASLR: an offset is only recorded, never applied (see `kernel::aslr`),
    // so HW_SEC_KASLR stays clear. User ASLR is always on.
    s |= HW_SEC_ASLR;
    // The kernel is built with `-Z stack-protector=strong`; the guard is live
    // once installed (only whether it is set is reported, never its value).
    // SAFETY: a plain aligned u64 load of the guard static.
    let guard = unsafe { core::ptr::read_volatile(core::ptr::addr_of!(crate::kernel::canary::__stack_chk_guard)) };
    if guard != 0 { s |= HW_SEC_STACK_CANARY; }
    if crate::kernel::exec_sig::is_enforcing() { s |= HW_SEC_EXEC_SIG; }
    let (_reseeds, rdseed, rdrand) = crate::kernel::rng::status();
    if rdrand { s |= HW_SEC_RDRAND; }
    if rdseed { s |= HW_SEC_RDSEED; }
    s |= HW_SEC_SECCOMP;
    s
}

pub(super) fn sys_hw_kernel(pid: ProcessId, out_ptr: u64) -> SyscallResult {
    let mut k = HwKernelInfo::zeroed();
    put_str(&mut k.version, env!("CARGO_PKG_VERSION").as_bytes());
    let build: &[u8] = if cfg!(debug_assertions) { b"debug, x86_64" } else { b"release, x86_64" };
    put_str(&mut k.build, build);
    let ticks = crate::kernel::interrupts::get_ticks();
    k.uptime_ms = ticks.saturating_mul(10);
    k.tick_hz = 100;
    k.security = security_bits();
    k.cpus_online = crate::kernel::smp::cpu_count().max(1);
    k.processes = crate::kernel::scheduler::SCHEDULER
        .lock()
        .list_processes()
        .iter()
        .filter(|p| p.state != crate::kernel::scheduler::ProcessState::Terminated)
        .count() as u32;
    copy_object_to_user(pid, out_ptr, &k)?;
    Ok(0)
}

// ── Devices ──────────────────────────────────────────────────────────────────

pub(super) fn sys_hw_devices(pid: ProcessId, out_ptr: u64) -> SyscallResult {
    use crate::drivers::{ac97, battery, framebuffer as fb, virtio_gpu, xhci};
    let mut d = HwDevicesInfo::zeroed();
    d.display_backend = if virtio_gpu::is_active() {
        HW_DISPLAY_VIRTIO_GPU
    } else if fb::is_active() {
        HW_DISPLAY_BGA
    } else {
        HW_DISPLAY_NONE
    };
    if d.display_backend != HW_DISPLAY_NONE {
        d.display_width = fb::width();
        d.display_height = fb::height();
        d.display_pitch = fb::pitch();
        d.display_bytes = fb::size_bytes();
    }
    d.audio = if ac97::is_active() { HW_AUDIO_AC97 } else { HW_AUDIO_NONE };
    d.battery = battery::present() as u32;
    if let Some((ver, ports, slots)) = xhci::controller_summary() {
        d.usb_active = 1;
        d.usb_hci_version = ver as u32;
        d.usb_ports = ports as u32;
        d.usb_slots = slots as u32;
    }
    d.block_devices = crate::drivers::blockdev::devices().len() as u32;
    copy_object_to_user(pid, out_ptr, &d)?;
    Ok(0)
}

// ── Network ──────────────────────────────────────────────────────────────────

pub(super) fn sys_hw_net(pid: ProcessId, buf: u64, max: u64) -> SyscallResult {
    use crate::drivers::network::{InterfaceState, NETWORK};
    let recs: Vec<HwNetIf> = {
        let net = NETWORK.lock();
        net.interfaces
            .iter()
            .take(MAX_NET)
            .map(|i| {
                let mut r = HwNetIf::zeroed();
                put_str(&mut r.name, i.name.as_bytes());
                r.mac = i.mac.0;
                r.ip = i.ip.0;
                r.netmask = i.netmask.0;
                r.gateway = i.gateway.0;
                r.up = (i.state == InterfaceState::Up) as u32;
                r.mtu = if i.name == "lo" { 65536 } else { 1500 };
                r
            })
            .collect()
    };
    copy_list(pid, buf, max, &recs)
}
