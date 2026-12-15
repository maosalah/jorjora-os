//! Data gathering (one snapshot per Refresh) and the per-section content
//! (`report::Block`s) built from it in the current language.

use alloc::string::String;
use alloc::vec::Vec;

use mikro_gui::apptheme;
use mikro_gui::desktop_config::DesktopConfig;
use mikro_gui::i18n::{self, fmt, tr, DateTime, Locale};
use mikro_gui::sys;

use crate::hwdb::{self, cstr, FeatureWords};
use crate::report::{num_key, Block, Col, Table, Tone};

// ── Sections ─────────────────────────────────────────────────────────────────

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Sec {
    Overview,
    Cpu,
    Memory,
    Display,
    Storage,
    Audio,
    Network,
    Usb,
    Pci,
    Power,
    Firmware,
    Os,
    Kernel,
    Security,
    Services,
    Processes,
    Users,
}

/// A sidebar row: a group label or a section.
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Nav {
    Group(&'static str),
    Item(Sec),
}

pub const NAV: &[Nav] = &[
    Nav::Item(Sec::Overview),
    Nav::Group("sysinfo.grp.hardware"),
    Nav::Item(Sec::Cpu),
    Nav::Item(Sec::Memory),
    Nav::Item(Sec::Display),
    Nav::Item(Sec::Storage),
    Nav::Item(Sec::Audio),
    Nav::Item(Sec::Network),
    Nav::Item(Sec::Usb),
    Nav::Item(Sec::Pci),
    Nav::Item(Sec::Power),
    Nav::Item(Sec::Firmware),
    Nav::Group("sysinfo.grp.software"),
    Nav::Item(Sec::Os),
    Nav::Item(Sec::Kernel),
    Nav::Item(Sec::Security),
    Nav::Item(Sec::Services),
    Nav::Item(Sec::Processes),
    Nav::Item(Sec::Users),
];

/// Every section, in sidebar order.
pub fn sections() -> Vec<Sec> {
    NAV.iter().filter_map(|n| if let Nav::Item(s) = n { Some(*s) } else { None }).collect()
}

impl Sec {
    pub fn key(self) -> &'static str {
        match self {
            Sec::Overview => "sysinfo.nav.overview",
            Sec::Cpu => "sysinfo.nav.cpu",
            Sec::Memory => "sysinfo.nav.memory",
            Sec::Display => "sysinfo.nav.display",
            Sec::Storage => "sysinfo.nav.storage",
            Sec::Audio => "sysinfo.nav.audio",
            Sec::Network => "sysinfo.nav.network",
            Sec::Usb => "sysinfo.nav.usb",
            Sec::Pci => "sysinfo.nav.pci",
            Sec::Power => "sysinfo.nav.power",
            Sec::Firmware => "sysinfo.nav.firmware",
            Sec::Os => "sysinfo.nav.os",
            Sec::Kernel => "sysinfo.nav.kernel",
            Sec::Security => "sysinfo.nav.security",
            Sec::Services => "sysinfo.nav.services",
            Sec::Processes => "sysinfo.nav.processes",
            Sec::Users => "sysinfo.nav.users",
        }
    }
    /// Sidebar badge colour.
    pub fn color(self) -> u32 {
        match self {
            Sec::Overview => 0x5B6CF0,
            Sec::Cpu => 0x2F80ED,
            Sec::Memory => 0x9B6FE8,
            Sec::Display => 0x2BB3C0,
            Sec::Storage => 0x7C8496,
            Sec::Audio => 0xE0763C,
            Sec::Network => 0x2FA86A,
            Sec::Usb => 0x4A90D9,
            Sec::Pci => 0x8E6E53,
            Sec::Power => 0xD99A1E,
            Sec::Firmware => 0x6B7A8F,
            Sec::Os => 0x5B6CF0,
            Sec::Kernel => 0xD15B9E,
            Sec::Security => 0xE0584F,
            Sec::Services => 0x3D9970,
            Sec::Processes => 0x2F80ED,
            Sec::Users => 0xC77D2E,
        }
    }
    /// Badge glyph (an identifier-like abbreviation, not translated).
    pub fn glyph(self) -> &'static str {
        match self {
            Sec::Overview => "i",
            Sec::Cpu => "C",
            Sec::Memory => "M",
            Sec::Display => "D",
            Sec::Storage => "S",
            Sec::Audio => "A",
            Sec::Network => "N",
            Sec::Usb => "U",
            Sec::Pci => "P",
            Sec::Power => "B",
            Sec::Firmware => "F",
            Sec::Os => "O",
            Sec::Kernel => "K",
            Sec::Security => "#",
            Sec::Services => "S",
            Sec::Processes => "P",
            Sec::Users => "U",
        }
    }
    /// Does the section show the (ticking) uptime?
    pub fn live(self) -> bool {
        matches!(self, Sec::Overview | Sec::Os | Sec::Kernel)
    }
}

/// Table ids (sort state slots in the app).
pub const T_PCI: u8 = 0;
pub const T_USB: u8 = 1;
pub const T_DISKS: u8 = 2;
pub const T_ACPI: u8 = 3;
pub const T_SERVICES: u8 = 4;
pub const T_MODES: u8 = 5;
pub const T_PROCS: u8 = 6;
pub const T_USERS: u8 = 7;
pub const N_TABLES: usize = 8;

// ── Snapshot ─────────────────────────────────────────────────────────────────

pub struct Data {
    pub cpu: sys::HwCpuInfo,
    pub pci: Vec<sys::HwPciDev>,
    pub usb: Vec<sys::HwUsbDev>,
    pub fw: sys::HwFirmwareInfo,
    pub kern: sys::HwKernelInfo,
    pub dev: sys::HwDevicesInfo,
    pub net: Vec<sys::HwNetIf>,
    pub mem: Option<sys::MemInfo>,
    pub si: sys::SysInfo,
    pub uname: sys::SysUname,
    pub blk: Vec<sys::BlkDevInfo>,
    pub svcs: Vec<sys::SvcInfo>,
    pub procs: Vec<sys::ProcInfo>,
    pub users: Vec<sys::UserAccount>,
    pub session: sys::SessionInfo,
    pub modes: Vec<sys::DisplayMode>,
    /// Wall clock (UTC seconds) at the snapshot, and the local offset.
    pub now: i64,
    pub tz_min: i32,
    pub h24: bool,
    /// `vdso_uptime_ms` at the snapshot (the uptime ticks on from here).
    pub taken_ms: i64,
}

pub fn now_ms() -> i64 {
    let t = sys::vdso_uptime_ms();
    if t >= 0 { t } else { sys::gettime() * 1000 }
}

impl Data {
    pub fn gather() -> Data {
        let mut mem = sys::MemInfo::zeroed();
        let mem = if sys::meminfo(&mut mem) >= 0 && mem.total_ram > 0 { Some(mem) } else { None };
        let mut si = sys::SysInfo::zeroed();
        sys::sysinfo(&mut si);
        let mut uname = sys::SysUname::zeroed();
        sys::uname(&mut uname);
        let blk = {
            const MAX: usize = 64;
            let mut buf = alloc::vec![sys::BlkDevInfo::zeroed(); MAX];
            let n = unsafe { sys::syscall3(sys::SYS_BLK_LIST, buf.as_mut_ptr() as u64, MAX as u64, 0) };
            buf.truncate(n.clamp(0, MAX as i64) as usize);
            buf
        };
        let svcs = {
            let mut buf = [sys::SvcInfo::zeroed(); 64];
            let n = sys::svc_list(&mut buf);
            buf[..n.clamp(0, 64) as usize].to_vec()
        };
        let mut procs = Vec::new();
        let mut p = sys::ProcInfo::zeroed();
        let mut i = 0u64;
        while procs.len() < 256 && sys::procinfo(i, &mut p) > 0 {
            if p.state != 6 {
                procs.push(p);
            }
            i += 1;
        }
        let cfg = DesktopConfig::load();
        Data {
            cpu: sys::hw_cpu(),
            pci: sys::hw_pci(),
            usb: sys::hw_usb(),
            fw: sys::hw_firmware(),
            kern: sys::hw_kernel(),
            dev: sys::hw_devices(),
            net: sys::hw_net(),
            mem,
            si,
            uname,
            blk,
            svcs,
            procs,
            users: sys::user_accounts(),
            session: sys::session_info(),
            modes: sys::display_modes(),
            now: sys::gettime(),
            tz_min: cfg.tz_offset_min,
            h24: cfg.clock_24h,
            taken_ms: now_ms(),
        }
    }

    /// Re-read only the fast-changing kernel numbers (uptime).
    pub fn tick(&mut self) {
        self.kern = sys::hw_kernel();
        self.now = sys::gettime();
        self.taken_ms = now_ms();
    }

    fn uptime_secs(&self) -> u64 {
        self.kern.uptime_ms / 1000
    }

    fn features(&self) -> FeatureWords {
        let c = &self.cpu;
        FeatureWords {
            l1_ecx: c.leaf1_ecx,
            l1_edx: c.leaf1_edx,
            l7_ebx: c.leaf7_ebx,
            l7_ecx: c.leaf7_ecx,
            l7_edx: c.leaf7_edx,
            e1_ecx: c.ext1_ecx,
            e1_edx: c.ext1_edx,
        }
    }

    fn hypervisor(&self) -> &str {
        hwdb::hypervisor_name(cstr(&self.cpu.hypervisor))
    }

    fn cpu_name(&self) -> String {
        let b = cstr(&self.cpu.brand);
        if !b.is_empty() {
            String::from(b)
        } else {
            String::from(hwdb::cpu_vendor_name(cstr(&self.cpu.vendor)))
        }
    }

    fn disks(&self) -> impl Iterator<Item = &sys::BlkDevInfo> {
        self.blk.iter().filter(|b| b.kind == sys::BLK_KIND_DISK)
    }

    fn pci_of_class(&self, class: u8) -> impl Iterator<Item = &sys::HwPciDev> {
        self.pci.iter().filter(move |d| d.class == class)
    }

    fn proc_name(&self, uid: u32) -> String {
        match uid {
            0 => String::from("root"),
            65534 => String::from("guest"),
            1 => String::from("system"),
            u => self.users.iter().find(|a| a.uid == u).map_or_else(|| fmt().int(u as i64), |a| a.name.clone()),
        }
    }
}

// ── Formatting helpers ───────────────────────────────────────────────────────

/// Substitute `args` for the `{}` placeholders of `tpl`, in order.
pub fn fill(tpl: &str, args: &[&str]) -> String {
    let mut out = String::new();
    let mut it = args.iter();
    let mut rest = tpl;
    while let Some(i) = rest.find("{}") {
        out.push_str(&rest[..i]);
        out.push_str(it.next().copied().unwrap_or(""));
        rest = &rest[i + 2..];
    }
    out.push_str(rest);
    out
}

fn int(n: u64) -> String {
    fmt().int(n as i64)
}
fn bytes(n: u64) -> String {
    fmt().bytes(n)
}
fn s(x: &str) -> String {
    String::from(x)
}
fn yes_no(b: bool) -> String {
    s(tr(if b { "sysinfo.yes" } else { "sysinfo.no" }))
}
fn kv(k: &'static str, v: String) -> Block {
    Block::Kv(s(tr(k)), v)
}
fn status(k: &'static str, v: &'static str, tone: Tone) -> Block {
    Block::Status(s(tr(k)), s(tr(v)), tone)
}

/// "1 d 4 h 03 min" / "4:03:12" (system-monitor style).
pub fn uptime(secs: u64) -> String {
    let f = fmt();
    let n = |v: u64| f.digits(&alloc::format!("{}", v));
    let n2 = |v: u64| f.digits(&alloc::format!("{:02}", v));
    if secs >= 86400 {
        fill(tr("sysmon.dur.dhm"), &[&n(secs / 86400), &n((secs / 3600) % 24), &n2((secs / 60) % 60)])
    } else {
        fill(tr("sysmon.dur.hms"), &[&n(secs / 3600), &n2((secs / 60) % 60), &n2(secs % 60)])
    }
}

fn freq(hz: u64) -> String {
    if hz >= 1_000_000_000 {
        fill(tr("sysinfo.ghz"), &[&fmt().decimal((hz / 10_000_000) as i64, 2)])
    } else {
        fill(tr("sysinfo.mhz"), &[&fmt().int((hz / 1_000_000) as i64)])
    }
}

fn date_time(d: &Data, unix: i64) -> String {
    let dt = DateTime::from_unix(unix + d.tz_min as i64 * 60);
    let f = fmt();
    fill("{} {}", &[&f.date_long(&dt), &f.time(dt.hour, dt.minute, d.h24)])
}

fn resolution(w: u32, h: u32) -> String {
    let f = fmt();
    fill("{} × {}", &[&f.digits(&alloc::format!("{}", w)), &f.digits(&alloc::format!("{}", h))])
}

fn pci_name(d: &sys::HwPciDev) -> String {
    match hwdb::pci_device_name(d.vendor, d.device) {
        Some(n) => s(n),
        None => {
            let sub = hwdb::pci_subclass_name(d.class, d.subclass, d.prog_if);
            if sub.is_empty() { s(tr(hwdb::pci_class_key(d.class))) } else { s(sub) }
        }
    }
}

fn vendor(id: u16) -> String {
    hwdb::vendor_name(id).map_or_else(|| hwdb::hex(id as u32, 4), s)
}

fn display_backend(b: u32) -> &'static str {
    match b {
        sys::HW_DISPLAY_VIRTIO_GPU => "virtio-gpu",
        sys::HW_DISPLAY_BGA => "Bochs VBE (BGA)",
        _ => "",
    }
}

fn lang_name(l: Locale) -> &'static str {
    match l {
        Locale::En => "English",
        Locale::Fr => "Français",
        Locale::Ar => "العربية",
    }
}

fn usb_name(u: &sys::HwUsbDev) -> String {
    let p = cstr(&u.product_name);
    if !p.is_empty() {
        return s(p);
    }
    hwdb::usb_device_name(u.vendor, u.product).map_or_else(|| s(tr(hwdb::usb_class_key(u.class))), s)
}

fn usb_vendor(u: &sys::HwUsbDev) -> String {
    let m = cstr(&u.manufacturer);
    if !m.is_empty() { s(m) } else { vendor(u.vendor) }
}

fn dash() -> String {
    s("—")
}

// ── Section content ──────────────────────────────────────────────────────────

/// One-line subtitle under the section title (counts), or "".
pub fn subtitle(sec: Sec, d: &Data) -> String {
    let n = |k: usize| fill(tr("sysinfo.n_items"), &[&int(k as u64)]);
    match sec {
        Sec::Pci => n(d.pci.len()),
        Sec::Usb => n(d.usb.len()),
        Sec::Storage => n(d.blk.len()),
        Sec::Services => n(d.svcs.len()),
        Sec::Processes => n(d.procs.len()),
        Sec::Users => n(d.users.len()),
        Sec::Network => n(d.net.len()),
        Sec::Firmware => n(d.fw.table_count as usize),
        Sec::Cpu => d.cpu_name(),
        Sec::Overview => fill(tr("sysinfo.ov.version"), &[cstr(&d.kern.version)]),
        _ => String::new(),
    }
}

/// The overview "machine" line: virtual machine (hypervisor) or PC.
pub fn machine_line(d: &Data) -> String {
    let hv = d.hypervisor();
    if hv.is_empty() { s(tr("sysinfo.ov.pc")) } else { fill(tr("sysinfo.ov.vm"), &[hv]) }
}

pub fn blocks(sec: Sec, d: &Data) -> Vec<Block> {
    let mut b = Vec::new();
    match sec {
        Sec::Overview => overview(&mut b, d),
        Sec::Cpu => cpu(&mut b, d),
        Sec::Memory => memory(&mut b, d),
        Sec::Display => display(&mut b, d),
        Sec::Storage => storage(&mut b, d),
        Sec::Audio => audio(&mut b, d),
        Sec::Network => network(&mut b, d),
        Sec::Usb => usb(&mut b, d),
        Sec::Pci => pci(&mut b, d),
        Sec::Power => power(&mut b, d),
        Sec::Firmware => firmware(&mut b, d),
        Sec::Os => os(&mut b, d),
        Sec::Kernel => kernel(&mut b, d),
        Sec::Security => security(&mut b, d),
        Sec::Services => services(&mut b, d),
        Sec::Processes => processes(&mut b, d),
        Sec::Users => users(&mut b, d),
    }
    b
}

fn overview(b: &mut Vec<Block>, d: &Data) {
    b.push(kv("sysinfo.ov.machine", machine_line(d)));
    b.push(kv("sysinfo.nav.cpu", fill(tr("sysinfo.ov.cpu"), &[&d.cpu_name(), &int(d.cpu.logical_cpus.max(1) as u64)])));
    b.push(kv("sysinfo.nav.memory", d.mem.map_or_else(|| s(tr("sysinfo.unknown")), |m| bytes(m.total_ram))));
    let gfx = if d.dev.display_backend == sys::HW_DISPLAY_NONE {
        s(tr("sysinfo.not_detected"))
    } else {
        fill("{} · {}", &[display_backend(d.dev.display_backend), &resolution(d.dev.display_width, d.dev.display_height)])
    };
    b.push(kv("sysinfo.ov.graphics", gfx));
    let total: u64 = d.disks().map(|x| x.sectors.saturating_mul(x.sector_size as u64)).sum();
    let ndisks = d.disks().count();
    b.push(kv(
        "sysinfo.nav.storage",
        if ndisks == 0 { s(tr("sysinfo.not_detected")) } else { fill(tr("sysinfo.ov.disks"), &[&bytes(total), &int(ndisks as u64)]) },
    ));
    let net = d
        .net
        .iter()
        .find(|n| cstr(&n.name) != "lo" && n.up == 1 && n.ip != [0; 4])
        .map_or_else(|| s(tr("sysinfo.ov.offline")), |n| fill("{} · {}", &[cstr(&n.name), &hwdb::ipv4(&n.ip)]));
    b.push(kv("sysinfo.nav.network", net));
    b.push(kv("sysinfo.nav.audio", s(if d.dev.audio == sys::HW_AUDIO_AC97 { "AC'97" } else { tr("sysinfo.not_detected") })));
    b.push(kv("sysinfo.nav.usb", fill(tr("sysinfo.n_devices"), &[&int(d.usb.len() as u64)])));
    b.push(kv("sysinfo.nav.kernel", fill("MikroOS {} ({})", &[cstr(&d.kern.version), cstr(&d.kern.build)])));
    b.push(kv("sysinfo.os.uptime", uptime(live_uptime(d))));
}

fn cpu(b: &mut Vec<Block>, d: &Data) {
    let c = &d.cpu;
    b.push(kv("sysinfo.cpu.name", d.cpu_name()));
    let vs = cstr(&c.vendor);
    let vn = hwdb::cpu_vendor_name(vs);
    b.push(kv("sysinfo.cpu.vendor", if vn != vs { fill("{} ({})", &[vn, vs]) } else { s(vs) }));
    b.push(kv("sysinfo.cpu.fms", fill("{} / {} / {}", &[&int(c.family as u64), &int(c.model as u64), &int(c.stepping as u64)])));
    b.push(kv("sysinfo.cpu.cores", int(c.logical_cpus.max(1) as u64)));
    b.push(kv("sysinfo.cpu.freq", if c.tsc_hz > 0 { freq(c.tsc_hz) } else { s(tr("sysinfo.unknown")) }));
    if c.l1d_kb > 0 || c.l1i_kb > 0 {
        b.push(kv("sysinfo.cpu.l1", fill(tr("sysinfo.cpu.l1_v"), &[&bytes(c.l1d_kb as u64 * 1024), &bytes(c.l1i_kb as u64 * 1024)])));
    }
    if c.l2_kb > 0 {
        b.push(kv("sysinfo.cpu.l2", bytes(c.l2_kb as u64 * 1024)));
    }
    if c.l3_kb > 0 {
        b.push(kv("sysinfo.cpu.l3", bytes(c.l3_kb as u64 * 1024)));
    }
    if c.phys_bits > 0 {
        b.push(kv("sysinfo.cpu.addr", fill(tr("sysinfo.cpu.addr_v"), &[&int(c.phys_bits as u64), &int(c.virt_bits as u64)])));
    }
    let hv = d.hypervisor();
    b.push(kv("sysinfo.cpu.hv", if hv.is_empty() { s(tr("sysinfo.none")) } else { s(hv) }));
    let w = d.features();
    b.push(Block::Heading(s(tr("sysinfo.cpu.isa"))));
    let isa = hwdb::features(hwdb::ISA_FEATURES, &w);
    b.push(Block::Note(if isa.is_empty() { s(tr("sysinfo.none")) } else { isa.join(", ") }));
    b.push(Block::Heading(s(tr("sysinfo.cpu.sec"))));
    let sec = hwdb::features(hwdb::SECURITY_FEATURES, &w);
    b.push(Block::Note(if sec.is_empty() { s(tr("sysinfo.none")) } else { sec.join(", ") }));
}

fn memory(b: &mut Vec<Block>, d: &Data) {
    let Some(m) = d.mem else {
        b.push(Block::Note(s(tr("sysinfo.unknown"))));
        return;
    };
    let used = m.usable.saturating_sub(m.free);
    b.push(Block::Meter(s(tr("sysinfo.mem.used")), used, m.usable, fill(tr("sysinfo.of"), &[&bytes(used), &bytes(m.usable)])));
    b.push(kv("sysinfo.mem.installed", bytes(m.total_ram)));
    b.push(kv("sysinfo.mem.usable", bytes(m.usable)));
    b.push(kv("sysinfo.mem.free", bytes(m.free)));
    b.push(kv("sysinfo.mem.cache", bytes(m.page_cache)));
    if m.kernel_heap_total > 0 {
        b.push(Block::Meter(
            s(tr("sysinfo.mem.heap")),
            m.kernel_heap_used,
            m.kernel_heap_total,
            fill(tr("sysinfo.of"), &[&bytes(m.kernel_heap_used), &bytes(m.kernel_heap_total)]),
        ));
    }
    if d.si.heap_peak > 0 {
        b.push(kv("sysinfo.mem.heap_peak", bytes(d.si.heap_peak)));
    }
    b.push(kv(
        "sysinfo.mem.zram",
        if m.zram_stored > 0 { fill(tr("sysinfo.mem.zram_v"), &[&bytes(m.zram_stored), &bytes(m.zram_compressed)]) } else { s(tr("sysinfo.none")) },
    ));
    b.push(kv("sysinfo.mem.oom", int(m.oom_kills)));
}

fn display(b: &mut Vec<Block>, d: &Data) {
    let adapters: Vec<String> = d.pci_of_class(0x03).map(|p| fill("{} {}", &[&vendor(p.vendor), &pci_name(p)])).collect();
    b.push(kv("sysinfo.disp.adapter", if adapters.is_empty() { s(tr("sysinfo.not_detected")) } else { adapters.join(", ") }));
    let dv = &d.dev;
    if dv.display_backend == sys::HW_DISPLAY_NONE {
        b.push(status("sysinfo.disp.driver", "sysinfo.not_detected", Tone::Warn));
        return;
    }
    b.push(kv("sysinfo.disp.driver", s(display_backend(dv.display_backend))));
    b.push(kv("sysinfo.disp.res", resolution(dv.display_width, dv.display_height)));
    b.push(kv("sysinfo.disp.depth", fill(tr("sysinfo.disp.bits"), &[&int(32)])));
    b.push(kv("sysinfo.disp.fb", bytes(dv.display_bytes)));
    b.push(kv("sysinfo.disp.scale", fmt().percent(apptheme::ui_scale() as i64 * 100)));
    b.push(Block::Heading(s(tr("sysinfo.disp.modes"))));
    let mut t = Table::new(
        T_MODES,
        alloc::vec![Col::new(tr("sysinfo.col.resolution"), 3, false), Col::new(tr("sysinfo.col.refresh"), 2, true), Col::new(tr("sysinfo.col.status"), 2, false)],
        tr("sysinfo.none"),
    );
    for m in &d.modes {
        t.row_keyed(
            alloc::vec![
                resolution(m.width, m.height),
                fill(tr("sysinfo.hz"), &[&int(m.refresh_hz as u64)]),
                if m.is_current() { s(tr("sysinfo.current")) } else { String::new() },
            ],
            alloc::vec![Some(num_key(m.width as u64 * 100_000 + m.height as u64)), Some(num_key(m.refresh_hz as u64))],
        );
    }
    b.push(Block::Table(t));
}

fn storage(b: &mut Vec<Block>, d: &Data) {
    let total: u64 = d.disks().map(|x| x.sectors.saturating_mul(x.sector_size as u64)).sum();
    b.push(kv("sysinfo.storage.total", bytes(total)));
    let ctrls: Vec<String> = d.pci_of_class(0x01).map(|p| fill("{} {}", &[&vendor(p.vendor), &pci_name(p)])).collect();
    if !ctrls.is_empty() {
        b.push(kv("sysinfo.storage.ctrl", ctrls.join(", ")));
    }
    let mut t = Table::new(
        T_DISKS,
        alloc::vec![
            Col::new(tr("sysinfo.col.name"), 2, false),
            Col::new(tr("sysinfo.col.model"), 5, false),
            Col::new(tr("sysinfo.col.type"), 2, false),
            Col::new(tr("sysinfo.col.size"), 2, true),
            Col::new(tr("sysinfo.col.mount"), 3, false),
        ],
        tr("sysinfo.storage.none"),
    );
    for x in &d.blk {
        let size = x.sectors.saturating_mul(x.sector_size as u64);
        let part = x.kind == sys::BLK_KIND_PARTITION;
        let model = if part { fill(tr("sysinfo.storage.on"), &[cstr(&x.parent)]) } else { s(cstr(&x.model)) };
        let mnt = cstr(&x.mounted_on);
        t.row_keyed(
            alloc::vec![
                s(cstr(&x.name)),
                model,
                s(tr(if part { "sysinfo.partition" } else { "sysinfo.disk" })),
                bytes(size),
                if mnt.is_empty() { dash() } else { s(mnt) },
            ],
            alloc::vec![None, None, None, Some(num_key(size))],
        );
    }
    b.push(Block::Table(t));
}

fn audio(b: &mut Vec<Block>, d: &Data) {
    let devs: Vec<String> = d.pci_of_class(0x04).map(|p| fill("{} {}", &[&vendor(p.vendor), &pci_name(p)])).collect();
    b.push(kv("sysinfo.audio.device", if devs.is_empty() { s(tr("sysinfo.not_detected")) } else { devs.join(", ") }));
    let on = d.dev.audio == sys::HW_AUDIO_AC97;
    b.push(kv("sysinfo.audio.driver", if on { s("AC'97") } else { s(tr("sysinfo.none")) }));
    b.push(if on { status("sysinfo.col.status", "sysinfo.active", Tone::Good) } else { status("sysinfo.col.status", "sysinfo.inactive", Tone::Warn) });
    if on {
        b.push(kv("sysinfo.audio.out", s(tr("sysinfo.audio.out_v"))));
    }
}

fn network(b: &mut Vec<Block>, d: &Data) {
    let nics: Vec<&sys::HwPciDev> = d.pci_of_class(0x02).collect();
    if nics.is_empty() {
        b.push(kv("sysinfo.net.adapter", s(tr("sysinfo.not_detected"))));
    }
    for p in nics {
        let drv = cstr(&p.driver);
        let name = fill("{} {}", &[&vendor(p.vendor), &pci_name(p)]);
        b.push(kv("sysinfo.net.adapter", if drv.is_empty() { name } else { fill("{} ({})", &[&name, drv]) }));
    }
    for n in &d.net {
        let name = cstr(&n.name);
        b.push(Block::Heading(if name == "lo" { fill("{} ({})", &[name, tr("sysinfo.net.loopback")]) } else { s(name) }));
        b.push(if n.up == 1 { status("sysinfo.col.status", "sysinfo.up", Tone::Good) } else { status("sysinfo.col.status", "sysinfo.down", Tone::Warn) });
        if n.mac != [0; 6] {
            b.push(kv("sysinfo.net.mac", hwdb::mac(&n.mac)));
        }
        b.push(kv("sysinfo.net.ipv4", if n.ip == [0; 4] { s(tr("sysinfo.net.noaddr")) } else { hwdb::ipv4(&n.ip) }));
        if n.ip != [0; 4] {
            b.push(kv("sysinfo.net.mask", hwdb::ipv4(&n.netmask)));
            if n.gateway != [0; 4] {
                b.push(kv("sysinfo.net.gw", hwdb::ipv4(&n.gateway)));
            }
        }
        b.push(kv("sysinfo.net.mtu", int(n.mtu as u64)));
    }
}

fn usb(b: &mut Vec<Block>, d: &Data) {
    let dv = &d.dev;
    if dv.usb_active == 0 {
        b.push(status("sysinfo.usb.controller", "sysinfo.usb.nohc", Tone::Warn));
    } else {
        let ctrl = d.pci.iter().find(|p| p.class == 0x0C && p.subclass == 0x03 && p.prog_if == 0x30);
        let name = ctrl.map_or_else(|| s("xHCI"), |p| fill("{} {}", &[&vendor(p.vendor), &pci_name(p)]));
        b.push(kv("sysinfo.usb.controller", name));
        b.push(kv("sysinfo.usb.version", fill("xHCI {}", &[&hwdb::bcd_version(dv.usb_hci_version as u16)])));
        b.push(kv("sysinfo.usb.ports", int(dv.usb_ports as u64)));
        b.push(kv("sysinfo.usb.slots", int(dv.usb_slots as u64)));
    }
    let mut t = Table::new(
        T_USB,
        alloc::vec![
            Col::new(tr("sysinfo.col.port"), 1, true),
            Col::new(tr("sysinfo.col.device"), 4, false),
            Col::new(tr("sysinfo.col.vendor"), 3, false),
            Col::new(tr("sysinfo.col.id"), 2, false),
            Col::new(tr("sysinfo.col.speed"), 3, false),
            Col::new(tr("sysinfo.col.class"), 3, false),
            Col::new(tr("sysinfo.col.driver"), 2, false),
        ],
        tr("sysinfo.usb.none"),
    );
    for u in &d.usb {
        let drv = cstr(&u.driver);
        t.row_keyed(
            alloc::vec![
                fmt().int(u.port as i64),
                usb_name(u),
                usb_vendor(u),
                hwdb::id_pair(u.vendor, u.product),
                fill("{} · USB {}", &[tr(hwdb::usb_speed_key(u.speed)), &hwdb::bcd_version(u.usb_version)]),
                s(tr(hwdb::usb_class_key(u.class))),
                if drv.is_empty() { dash() } else { s(drv) },
            ],
            alloc::vec![Some(num_key(u.port as u64)), None, None, None, Some(num_key(u.speed as u64))],
        );
    }
    b.push(Block::Table(t));
}

fn pci(b: &mut Vec<Block>, d: &Data) {
    let mut t = Table::new(
        T_PCI,
        alloc::vec![
            Col::new(tr("sysinfo.col.slot"), 2, false),
            Col::new(tr("sysinfo.col.vendor"), 3, false),
            Col::new(tr("sysinfo.col.device"), 5, false),
            Col::new(tr("sysinfo.col.class"), 3, false),
            Col::new(tr("sysinfo.col.id"), 2, false),
            Col::new(tr("sysinfo.col.driver"), 2, false),
        ],
        tr("sysinfo.pci.none"),
    );
    for p in &d.pci {
        let drv = cstr(&p.driver);
        t.row(alloc::vec![
            hwdb::pci_slot(p.bus, p.dev, p.func),
            vendor(p.vendor),
            pci_name(p),
            s(tr(hwdb::pci_class_key(p.class))),
            hwdb::id_pair(p.vendor, p.device),
            if drv.is_empty() { dash() } else { s(drv) },
        ]);
    }
    b.push(Block::Table(t));
}

fn power(b: &mut Vec<Block>, d: &Data) {
    let bat = d.dev.battery != 0;
    b.push(kv("sysinfo.power.battery", s(tr(if bat { "sysinfo.power.present" } else { "sysinfo.power.nobattery" }))));
    b.push(kv("sysinfo.power.source", s(tr(if bat { "sysinfo.power.src_batt" } else { "sysinfo.power.src_ac" }))));
    if bat {
        b.push(Block::Note(s(tr("sysinfo.power.no_level"))));
    }
    let f = d.fw.flags;
    let acpi = d.fw.acpi != 0;
    b.push(if acpi && f & sys::HW_ACPI_S5 != 0 {
        status("sysinfo.power.softoff", "sysinfo.supported", Tone::Good)
    } else {
        status("sysinfo.power.softoff", "sysinfo.unsupported", Tone::Warn)
    });
    b.push(if acpi && f & sys::HW_ACPI_RESET_REG != 0 {
        status("sysinfo.power.reset", "sysinfo.supported", Tone::Good)
    } else {
        status("sysinfo.power.reset", "sysinfo.unsupported", Tone::Neutral)
    });
}

fn firmware(b: &mut Vec<Block>, d: &Data) {
    let fw = &d.fw;
    b.push(kv("sysinfo.fw.type", s(tr("sysinfo.fw.bios"))));
    if fw.acpi == 0 {
        b.push(status("sysinfo.fw.acpi", "sysinfo.not_detected", Tone::Warn));
        return;
    }
    let rev = if fw.rsdp_revision >= 2 { "2.0+" } else { "1.0" };
    b.push(kv("sysinfo.fw.acpi", fill("ACPI {}", &[rev])));
    let oem = cstr(&fw.oem_id);
    b.push(kv("sysinfo.fw.oem", if oem.is_empty() { dash() } else { s(oem) }));
    b.push(kv("sysinfo.fw.root", s(if fw.flags & sys::HW_ACPI_XSDT != 0 { "XSDT" } else { "RSDT" })));
    b.push(kv("sysinfo.fw.cpus", int(fw.cpus as u64)));
    b.push(kv("sysinfo.fw.ioapics", int(fw.ioapics as u64)));
    b.push(kv("sysinfo.fw.overrides", int(fw.overrides as u64)));
    if fw.sci_irq != 0 {
        b.push(kv("sysinfo.fw.sci", fill("IRQ {}", &[&int(fw.sci_irq as u64)])));
    }
    b.push(kv("sysinfo.fw.hpet", yes_no(fw.flags & sys::HW_ACPI_HPET != 0)));
    b.push(Block::Heading(s(tr("sysinfo.fw.tables"))));
    let mut t = Table::new(
        T_ACPI,
        alloc::vec![
            Col::new(tr("sysinfo.col.signature"), 2, false),
            Col::new(tr("sysinfo.col.revision"), 2, true),
            Col::new(tr("sysinfo.col.size"), 2, true),
            Col::new(tr("sysinfo.col.checksum"), 2, false),
        ],
        tr("sysinfo.none"),
    );
    for tb in fw.tables.iter().take(fw.table_count as usize) {
        let sig: String = tb.signature.iter().map(|&c| if (0x20..0x7F).contains(&c) { c as char } else { '?' }).collect();
        t.row_keyed(
            alloc::vec![
                sig,
                int(tb.revision as u64),
                bytes(tb.length as u64),
                s(tr(if tb.checksum_ok != 0 { "sysinfo.valid" } else { "sysinfo.invalid" })),
            ],
            alloc::vec![None, Some(num_key(tb.revision as u64)), Some(num_key(tb.length as u64))],
        );
    }
    b.push(Block::Table(t));
}

fn os(b: &mut Vec<Block>, d: &Data) {
    let name = cstr(&d.uname.sysname);
    b.push(kv("sysinfo.os.name", s(if name.is_empty() { "MikroOS" } else { name })));
    b.push(kv("sysinfo.os.version", s(cstr(&d.uname.release))));
    b.push(kv("sysinfo.os.host", s(cstr(&d.uname.nodename))));
    b.push(kv("sysinfo.os.arch", s(cstr(&d.uname.machine))));
    let user = if d.session.has_session != 0 { s(cstr(&d.session.username)) } else { dash() };
    b.push(kv("sysinfo.os.user", user));
    b.push(kv("sysinfo.os.lang", s(lang_name(i18n::locale()))));
    b.push(kv("sysinfo.os.theme", s(tr(if apptheme::dark() { "sysinfo.os.dark" } else { "sysinfo.os.light" }))));
    let now = d.now + (now_ms() - d.taken_ms).max(0) / 1000;
    if d.now > 0 {
        b.push(kv("sysinfo.os.time", date_time(d, now)));
        b.push(kv("sysinfo.os.boot", date_time(d, now - live_uptime(d) as i64)));
    }
    b.push(kv("sysinfo.os.uptime", uptime(live_uptime(d))));
}

/// Uptime advanced by the time since the snapshot (no syscall per frame).
pub fn live_uptime(d: &Data) -> u64 {
    d.uptime_secs() + ((now_ms() - d.taken_ms).max(0) / 1000) as u64
}

fn kernel(b: &mut Vec<Block>, d: &Data) {
    let k = &d.kern;
    b.push(kv("sysinfo.k.version", fill("MikroOS {}", &[cstr(&k.version)])));
    b.push(kv("sysinfo.k.build", s(cstr(&k.build))));
    b.push(kv("sysinfo.k.type", s(tr("sysinfo.k.micro"))));
    b.push(kv("sysinfo.k.cpus", int(k.cpus_online as u64)));
    b.push(kv("sysinfo.k.tick", fill(tr("sysinfo.hz"), &[&int(k.tick_hz as u64)])));
    b.push(kv("sysinfo.k.procs", int(k.processes as u64)));
    if d.si.heap_allocated > 0 {
        b.push(kv("sysinfo.mem.heap", fill(tr("sysinfo.k.heap_v"), &[&bytes(d.si.heap_allocated), &bytes(d.si.heap_peak)])));
    }
    b.push(kv("sysinfo.os.uptime", uptime(live_uptime(d))));
}

fn security(b: &mut Vec<Block>, d: &Data) {
    let s_ = d.kern.security;
    let w = d.features();
    let on = |bit: u64| s_ & bit != 0;
    let cpu_has = |name: &str| hwdb::has_feature(hwdb::SECURITY_FEATURES, &w, name);
    // A protection the kernel turns on when the CPU has it.
    let hw = |b: &mut Vec<Block>, key: &'static str, bit: u64, cpu: &str| {
        b.push(if on(bit) {
            status(key, "sysinfo.on", Tone::Good)
        } else if !cpu_has(cpu) {
            status(key, "sysinfo.sec.no_cpu", Tone::Warn)
        } else {
            status(key, "sysinfo.off", Tone::Bad)
        });
    };
    hw(b, "sysinfo.sec.nx", sys::HW_SEC_NX, "NX");
    b.push(if on(sys::HW_SEC_WP) { status("sysinfo.sec.wp", "sysinfo.on", Tone::Good) } else { status("sysinfo.sec.wp", "sysinfo.off", Tone::Bad) });
    hw(b, "sysinfo.sec.smep", sys::HW_SEC_SMEP, "SMEP");
    hw(b, "sysinfo.sec.smap", sys::HW_SEC_SMAP, "SMAP");
    hw(b, "sysinfo.sec.umip", sys::HW_SEC_UMIP, "UMIP");
    b.push(if on(sys::HW_SEC_ASLR) { status("sysinfo.sec.aslr", "sysinfo.on", Tone::Good) } else { status("sysinfo.sec.aslr", "sysinfo.off", Tone::Bad) });
    b.push(if on(sys::HW_SEC_KASLR) {
        status("sysinfo.sec.kaslr", "sysinfo.on", Tone::Good)
    } else {
        status("sysinfo.sec.kaslr", "sysinfo.sec.kaslr_off", Tone::Warn)
    });
    b.push(if on(sys::HW_SEC_STACK_CANARY) {
        status("sysinfo.sec.canary", "sysinfo.on", Tone::Good)
    } else {
        status("sysinfo.sec.canary", "sysinfo.off", Tone::Bad)
    });
    b.push(if on(sys::HW_SEC_EXEC_SIG) {
        status("sysinfo.sec.execsig", "sysinfo.sec.enforced", Tone::Good)
    } else {
        status("sysinfo.sec.execsig", "sysinfo.sec.logonly", Tone::Warn)
    });
    let rng = match (on(sys::HW_SEC_RDRAND), on(sys::HW_SEC_RDSEED)) {
        (true, true) => Block::Status(s(tr("sysinfo.sec.rng")), s("RDRAND + RDSEED"), Tone::Good),
        (true, false) => Block::Status(s(tr("sysinfo.sec.rng")), s("RDRAND"), Tone::Good),
        (false, true) => Block::Status(s(tr("sysinfo.sec.rng")), s("RDSEED"), Tone::Good),
        _ => status("sysinfo.sec.rng", "sysinfo.sec.rng_sw", Tone::Warn),
    };
    b.push(rng);
    b.push(if on(sys::HW_SEC_SECCOMP) {
        status("sysinfo.sec.seccomp", "sysinfo.sec.available", Tone::Good)
    } else {
        status("sysinfo.sec.seccomp", "sysinfo.unsupported", Tone::Warn)
    });
    b.push(Block::Heading(s(tr("sysinfo.cpu.sec"))));
    let caps = hwdb::features(hwdb::SECURITY_FEATURES, &w);
    b.push(Block::Note(if caps.is_empty() { s(tr("sysinfo.none")) } else { caps.join(", ") }));
}

fn svc_state(code: u32) -> &'static str {
    match code {
        2 => "sysmon.state.running",
        1 => "sysmon.state.starting",
        3 => "sysmon.state.stopping",
        4 => "sysmon.state.failed",
        5 => "sysmon.state.disabled",
        _ => "sysmon.state.stopped",
    }
}

fn services(b: &mut Vec<Block>, d: &Data) {
    let running = d.svcs.iter().filter(|x| x.state == 2).count();
    b.push(kv("sysinfo.svc.running", fill(tr("sysinfo.of"), &[&int(running as u64), &int(d.svcs.len() as u64)])));
    let mut t = Table::new(
        T_SERVICES,
        alloc::vec![
            Col::new(tr("sysinfo.col.service"), 4, false),
            Col::new(tr("sysinfo.col.status"), 3, false),
            Col::new(tr("sysinfo.col.autostart"), 3, false),
            Col::new(tr("sysinfo.col.pid"), 2, true),
        ],
        tr("sysinfo.none"),
    );
    for x in &d.svcs {
        let name = core::str::from_utf8(x.name_bytes()).unwrap_or("?");
        t.row_keyed(
            alloc::vec![
                s(name),
                s(tr(svc_state(x.state))),
                yes_no(x.autostart != 0),
                if x.pid != 0 { alloc::format!("{}", x.pid) } else { dash() },
            ],
            alloc::vec![None, None, None, Some(num_key(x.pid))],
        );
    }
    b.push(Block::Table(t));
}

fn processes(b: &mut Vec<Block>, d: &Data) {
    let me = if d.session.has_session != 0 { Some(d.session.uid) } else { None };
    let running = d.procs.iter().filter(|p| p.state == 2).count();
    let mine = d.procs.iter().filter(|p| Some(p.uid) == me).count();
    let mem: u64 = d.procs.iter().map(|p| p.mem_kb).sum::<u64>() * 1024;
    b.push(kv("sysinfo.proc.total", int(d.procs.len() as u64)));
    b.push(kv("sysinfo.proc.running", int(running as u64)));
    if me.is_some() {
        b.push(kv("sysinfo.proc.mine", int(mine as u64)));
    }
    b.push(kv("sysinfo.proc.memory", bytes(mem)));
    b.push(Block::Heading(s(tr("sysinfo.proc.top"))));
    let mut t = Table::new(
        T_PROCS,
        alloc::vec![
            Col::new(tr("sysinfo.col.name"), 4, false),
            Col::new(tr("sysinfo.col.pid"), 2, true),
            Col::new(tr("sysinfo.col.user"), 3, false),
            Col::new(tr("sysinfo.col.memory"), 3, true),
        ],
        tr("sysinfo.none"),
    );
    let mut top: Vec<&sys::ProcInfo> = d.procs.iter().collect();
    top.sort_by(|a, c| c.mem_kb.cmp(&a.mem_kb).then(a.pid.cmp(&c.pid)));
    for p in top.into_iter().take(12) {
        let raw = core::str::from_utf8(p.name_bytes()).unwrap_or("?");
        let name = raw.rsplit('/').next().unwrap_or(raw);
        t.row_keyed(
            alloc::vec![s(name), alloc::format!("{}", p.pid), d.proc_name(p.uid), bytes(p.mem_kb * 1024)],
            alloc::vec![None, Some(num_key(p.pid)), None, Some(num_key(p.mem_kb))],
        );
    }
    b.push(Block::Table(t));
}

fn users(b: &mut Vec<Block>, d: &Data) {
    let mut t = Table::new(
        T_USERS,
        alloc::vec![
            Col::new(tr("sysinfo.col.user"), 4, false),
            Col::new(tr("sysinfo.col.uid"), 2, true),
            Col::new(tr("sysinfo.col.role"), 3, false),
            Col::new(tr("sysinfo.col.status"), 3, false),
        ],
        tr("sysinfo.users.none"),
    );
    for u in &d.users {
        let role = match u.role {
            0 => "sysinfo.role.guest",
            1 => "sysinfo.role.user",
            2 => "sysinfo.role.admin",
            _ => "sysinfo.role.root",
        };
        let st = if u.current {
            "sysinfo.users.current"
        } else if u.locked {
            "sysinfo.users.locked"
        } else {
            "sysinfo.users.idle"
        };
        t.row_keyed(
            alloc::vec![u.name.clone(), alloc::format!("{}", u.uid), s(tr(role)), s(tr(st))],
            alloc::vec![None, Some(num_key(u.uid as u64))],
        );
    }
    b.push(Block::Table(t));
}

/// The full plain-text report (every section, current language).
pub fn full_report(d: &Data) -> String {
    let mut out = String::new();
    out.push_str(tr("sysinfo.report.title"));
    out.push('\n');
    if d.now > 0 {
        out.push_str(&fill(tr("sysinfo.report.generated"), &[&date_time(d, d.now)]));
        out.push('\n');
    }
    out.push_str(&machine_line(d));
    out.push('\n');
    for sec in sections() {
        out.push('\n');
        out.push_str(&crate::report::section_text(tr(sec.key()), &blocks(sec, d)));
    }
    out
}
