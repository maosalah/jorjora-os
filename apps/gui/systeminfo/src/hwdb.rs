//! Pure lookup tables and formatting helpers for System Information:
//! well-known PCI / USB vendor and device names, PCI and USB class names,
//! CPU feature decoding, natural ("version-aware") string ordering, and
//! MAC / IPv4 / hex formatting.
//!
//! Depends on nothing but `alloc`, so the host test harness
//! (`tests/gui-host/tests/sysinfo_helpers.rs`) compiles it verbatim. Class
//! names are returned as i18n KEYS (translated by the caller); vendor,
//! device and feature names are proper nouns / identifiers and stay as is.

use alloc::string::String;
use alloc::vec::Vec;
use core::cmp::Ordering;

/// Well-known PCI / USB vendor IDs (the USB-IF and PCI-SIG share most
/// numbers for these companies). Sorted by ID for binary search.
static VENDORS: &[(u16, &str)] = &[
    (0x0409, "NEC"),
    (0x045E, "Microsoft"),
    (0x046D, "Logitech"),
    (0x04F2, "Chicony"),
    (0x0627, "QEMU"),
    (0x0781, "SanDisk"),
    (0x0951, "Kingston"),
    (0x0BDA, "Realtek"),
    (0x1002, "AMD (ATI)"),
    (0x1013, "Cirrus Logic"),
    (0x1022, "AMD"),
    (0x102B, "Matrox"),
    (0x1033, "NEC"),
    (0x1039, "SiS"),
    (0x104C, "Texas Instruments"),
    (0x106B, "Apple"),
    (0x10DE, "NVIDIA"),
    (0x10EC, "Realtek"),
    (0x1106, "VIA"),
    (0x1131, "Philips"),
    (0x1137, "Cisco"),
    (0x1180, "Ricoh"),
    (0x11AB, "Marvell"),
    (0x1217, "O2 Micro"),
    (0x1234, "QEMU / Bochs"),
    (0x1274, "Ensoniq"),
    (0x13F6, "C-Media"),
    (0x144D, "Samsung"),
    (0x14E4, "Broadcom"),
    (0x15AD, "VMware"),
    (0x168C, "Qualcomm Atheros"),
    (0x1912, "Renesas"),
    (0x1AF4, "Red Hat (virtio)"),
    (0x1B21, "ASMedia"),
    (0x1B36, "Red Hat (QEMU)"),
    (0x1B73, "Fresco Logic"),
    (0x1D6B, "Linux Foundation"),
    (0x1E0F, "KIOXIA"),
    (0x2109, "VIA Labs"),
    (0x2646, "Kingston"),
    (0x5143, "Qualcomm"),
    (0x8086, "Intel"),
    (0x80EE, "VirtualBox"),
];

/// Well-known PCI devices (vendor, device, name) — what QEMU, VirtualBox and
/// VMware commonly expose plus a few frequent real chips. Sorted by
/// (vendor, device).
static PCI_DEVICES: &[(u16, u16, &str)] = &[
    (0x1013, 0x00B8, "GD 5446 VGA"),
    (0x1022, 0x2000, "PCnet-PCI II Ethernet"),
    (0x10EC, 0x8029, "RTL-8029 Ethernet"),
    (0x10EC, 0x8139, "RTL-8139 Fast Ethernet"),
    (0x10EC, 0x8168, "RTL8111/8168 Gigabit Ethernet"),
    (0x1234, 0x1111, "Standard VGA (Bochs VBE)"),
    (0x15AD, 0x0405, "SVGA II Adapter"),
    (0x15AD, 0x0740, "VMCI Interface"),
    (0x15AD, 0x07B0, "VMXNET3 Ethernet"),
    (0x1AF4, 0x1000, "virtio network"),
    (0x1AF4, 0x1001, "virtio block"),
    (0x1AF4, 0x1002, "virtio memory balloon"),
    (0x1AF4, 0x1003, "virtio console"),
    (0x1AF4, 0x1005, "virtio RNG"),
    (0x1AF4, 0x1041, "virtio network (modern)"),
    (0x1AF4, 0x1042, "virtio block (modern)"),
    (0x1AF4, 0x1048, "virtio SCSI (modern)"),
    (0x1AF4, 0x1050, "virtio GPU"),
    (0x1AF4, 0x1052, "virtio input"),
    (0x1B36, 0x0001, "PCI-PCI bridge"),
    (0x1B36, 0x0008, "PCIe host bridge"),
    (0x1B36, 0x000D, "xHCI USB controller"),
    (0x1B36, 0x0010, "NVMe controller"),
    (0x1B36, 0x0100, "QXL paravirtual graphics"),
    (0x8086, 0x100E, "82540EM Gigabit Ethernet"),
    (0x8086, 0x10D3, "82574L Gigabit Ethernet"),
    (0x8086, 0x1237, "440FX host bridge (PMC)"),
    (0x8086, 0x2415, "82801AA AC'97 Audio"),
    (0x8086, 0x24CD, "82801DB EHCI USB2"),
    (0x8086, 0x2668, "ICH6 HD Audio"),
    (0x8086, 0x2918, "ICH9 LPC bridge"),
    (0x8086, 0x2922, "ICH9 SATA AHCI"),
    (0x8086, 0x2930, "ICH9 SMBus"),
    (0x8086, 0x2934, "ICH9 UHCI USB #1"),
    (0x8086, 0x293A, "ICH9 EHCI USB2 #1"),
    (0x8086, 0x293E, "ICH9 HD Audio"),
    (0x8086, 0x29C0, "Q35 DRAM controller"),
    (0x8086, 0x7000, "PIIX3 ISA bridge"),
    (0x8086, 0x7010, "PIIX3 IDE"),
    (0x8086, 0x7020, "PIIX3 USB (UHCI)"),
    (0x8086, 0x7113, "PIIX4 ACPI"),
    (0x80EE, 0xBEEF, "VirtualBox Graphics Adapter"),
    (0x80EE, 0xCAFE, "VirtualBox Guest Service"),
];

/// Well-known USB devices (vendor, product, name). Sorted.
static USB_DEVICES: &[(u16, u16, &str)] = &[
    (0x046D, 0x0825, "Webcam C270"),
    (0x046D, 0x082D, "HD Pro Webcam C920"),
    (0x0627, 0x0001, "QEMU USB Tablet"),
    (0x0627, 0x0002, "QEMU USB Mouse"),
    (0x0627, 0x0003, "QEMU USB Keyboard"),
    (0x1D6B, 0x0002, "USB 2.0 root hub"),
    (0x1D6B, 0x0003, "USB 3.0 root hub"),
];

fn find2(table: &[(u16, u16, &'static str)], a: u16, b: u16) -> Option<&'static str> {
    table.iter().find(|e| e.0 == a && e.1 == b).map(|e| e.2)
}

/// Vendor name for a PCI / USB vendor ID.
pub fn vendor_name(id: u16) -> Option<&'static str> {
    VENDORS.binary_search_by_key(&id, |e| e.0).ok().map(|i| VENDORS[i].1)
}

/// Device name for a well-known PCI device.
pub fn pci_device_name(vendor: u16, device: u16) -> Option<&'static str> {
    find2(PCI_DEVICES, vendor, device)
}

/// Device name for a well-known USB device.
pub fn usb_device_name(vendor: u16, product: u16) -> Option<&'static str> {
    find2(USB_DEVICES, vendor, product)
}

/// i18n key of a PCI base class.
pub fn pci_class_key(class: u8) -> &'static str {
    match class {
        0x00 => "sysinfo.pciclass.legacy",
        0x01 => "sysinfo.pciclass.storage",
        0x02 => "sysinfo.pciclass.network",
        0x03 => "sysinfo.pciclass.display",
        0x04 => "sysinfo.pciclass.multimedia",
        0x05 => "sysinfo.pciclass.memory",
        0x06 => "sysinfo.pciclass.bridge",
        0x07 => "sysinfo.pciclass.comm",
        0x08 => "sysinfo.pciclass.system",
        0x09 => "sysinfo.pciclass.input",
        0x0C => "sysinfo.pciclass.serialbus",
        0x0D => "sysinfo.pciclass.wireless",
        0x10 => "sysinfo.pciclass.crypto",
        0x11 => "sysinfo.pciclass.signal",
        0x12 => "sysinfo.pciclass.accel",
        _ => "sysinfo.pciclass.other",
    }
}

/// Technical sub-class / interface name (a standard identifier — the same
/// in every language), or "" if not one we name.
pub fn pci_subclass_name(class: u8, sub: u8, prog_if: u8) -> &'static str {
    match (class, sub, prog_if) {
        (0x01, 0x01, _) => "IDE",
        (0x01, 0x06, 0x01) => "SATA (AHCI)",
        (0x01, 0x06, _) => "SATA",
        (0x01, 0x08, 0x02) => "NVMe",
        (0x01, 0x08, _) => "NVM",
        (0x01, 0x00, _) => "SCSI",
        (0x01, 0x80, _) => "Mass storage",
        (0x02, 0x00, _) => "Ethernet",
        (0x02, 0x80, _) => "Network",
        (0x03, 0x00, _) => "VGA",
        (0x03, 0x80, _) => "Display",
        (0x04, 0x01, _) => "Audio",
        (0x04, 0x03, _) => "HD Audio",
        (0x05, 0x00, _) => "RAM",
        (0x06, 0x00, _) => "Host bridge",
        (0x06, 0x01, _) => "ISA bridge",
        (0x06, 0x04, _) => "PCI bridge",
        (0x06, 0x80, _) => "Bridge",
        (0x07, 0x00, _) => "Serial",
        (0x08, 0x80, _) => "System",
        (0x0C, 0x03, 0x00) => "USB (UHCI)",
        (0x0C, 0x03, 0x10) => "USB (OHCI)",
        (0x0C, 0x03, 0x20) => "USB (EHCI)",
        (0x0C, 0x03, 0x30) => "USB (xHCI)",
        (0x0C, 0x03, _) => "USB",
        (0x0C, 0x05, _) => "SMBus",
        _ => "",
    }
}

/// i18n key of a USB (interface) class.
pub fn usb_class_key(class: u8) -> &'static str {
    match class {
        0x01 => "sysinfo.usbclass.audio",
        0x02 | 0x0A => "sysinfo.usbclass.comm",
        0x03 => "sysinfo.usbclass.hid",
        0x06 => "sysinfo.usbclass.image",
        0x07 => "sysinfo.usbclass.printer",
        0x08 => "sysinfo.usbclass.storage",
        0x09 => "sysinfo.usbclass.hub",
        0x0B => "sysinfo.usbclass.smartcard",
        0x0E => "sysinfo.usbclass.video",
        0xE0 => "sysinfo.usbclass.wireless",
        0xFF => "sysinfo.usbclass.vendor",
        _ => "sysinfo.usbclass.other",
    }
}

/// i18n key of an xHCI port speed.
pub fn usb_speed_key(speed: u8) -> &'static str {
    match speed {
        1 => "sysinfo.speed.full",
        2 => "sysinfo.speed.low",
        3 => "sysinfo.speed.high",
        4 => "sysinfo.speed.super",
        5 => "sysinfo.speed.superplus",
        _ => "sysinfo.unknown",
    }
}

// ── CPU features ─────────────────────────────────────────────────────────────

/// Which CPUID word a feature bit lives in.
#[derive(Clone, Copy)]
pub enum Word {
    L1Ecx,
    L1Edx,
    L7Ebx,
    L7Ecx,
    L7Edx,
    E1Ecx,
    E1Edx,
}

/// The raw feature words of `HwCpuInfo`, in `Word` order.
#[derive(Clone, Copy, Default)]
pub struct FeatureWords {
    pub l1_ecx: u32,
    pub l1_edx: u32,
    pub l7_ebx: u32,
    pub l7_ecx: u32,
    pub l7_edx: u32,
    pub e1_ecx: u32,
    pub e1_edx: u32,
}

impl FeatureWords {
    pub fn has(&self, w: Word, bit: u32) -> bool {
        let v = match w {
            Word::L1Ecx => self.l1_ecx,
            Word::L1Edx => self.l1_edx,
            Word::L7Ebx => self.l7_ebx,
            Word::L7Ecx => self.l7_ecx,
            Word::L7Edx => self.l7_edx,
            Word::E1Ecx => self.e1_ecx,
            Word::E1Edx => self.e1_edx,
        };
        v & (1 << bit) != 0
    }
}

/// Instruction-set extensions worth listing, in display order.
pub static ISA_FEATURES: &[(&str, Word, u32)] = &[
    ("MMX", Word::L1Edx, 23),
    ("SSE", Word::L1Edx, 25),
    ("SSE2", Word::L1Edx, 26),
    ("SSE3", Word::L1Ecx, 0),
    ("SSSE3", Word::L1Ecx, 9),
    ("SSE4.1", Word::L1Ecx, 19),
    ("SSE4.2", Word::L1Ecx, 20),
    ("POPCNT", Word::L1Ecx, 23),
    ("AES-NI", Word::L1Ecx, 25),
    ("PCLMULQDQ", Word::L1Ecx, 1),
    ("XSAVE", Word::L1Ecx, 26),
    ("AVX", Word::L1Ecx, 28),
    ("F16C", Word::L1Ecx, 29),
    ("FMA", Word::L1Ecx, 12),
    ("AVX2", Word::L7Ebx, 5),
    ("BMI1", Word::L7Ebx, 3),
    ("BMI2", Word::L7Ebx, 8),
    ("AVX-512F", Word::L7Ebx, 16),
    ("SHA", Word::L7Ebx, 29),
    ("ADX", Word::L7Ebx, 19),
    ("LZCNT", Word::E1Ecx, 5),
    ("SYSCALL", Word::E1Edx, 11),
    ("1 GiB pages", Word::E1Edx, 26),
    ("RDTSCP", Word::E1Edx, 27),
    ("x86-64", Word::E1Edx, 29),
    ("VMX", Word::L1Ecx, 5),
    ("SVM", Word::E1Ecx, 2),
    ("x2APIC", Word::L1Ecx, 21),
    ("TSC-deadline", Word::L1Ecx, 24),
];

/// Security-relevant CPU capabilities (whether the CPU offers them — the
/// Security section reports what the kernel actually turned on).
pub static SECURITY_FEATURES: &[(&str, Word, u32)] = &[
    ("NX", Word::E1Edx, 20),
    ("SMEP", Word::L7Ebx, 7),
    ("SMAP", Word::L7Ebx, 20),
    ("UMIP", Word::L7Ecx, 2),
    ("RDRAND", Word::L1Ecx, 30),
    ("RDSEED", Word::L7Ebx, 18),
    ("CET-SS", Word::L7Ecx, 7),
    ("CET-IBT", Word::L7Edx, 20),
    ("PKU", Word::L7Ecx, 3),
    ("IBRS/IBPB", Word::L7Edx, 26),
    ("STIBP", Word::L7Edx, 27),
    ("SSBD", Word::L7Edx, 31),
    ("MD_CLEAR", Word::L7Edx, 10),
];

/// Names of the features in `table` that `w` reports.
pub fn features(table: &[(&'static str, Word, u32)], w: &FeatureWords) -> Vec<&'static str> {
    table.iter().filter(|(_, word, bit)| w.has(*word, *bit)).map(|(n, ..)| *n).collect()
}

/// Is a named feature in `table` present?
pub fn has_feature(table: &[(&'static str, Word, u32)], w: &FeatureWords, name: &str) -> bool {
    table.iter().any(|(n, word, bit)| *n == name && w.has(*word, *bit))
}

// ── Formatting ───────────────────────────────────────────────────────────────

/// NUL-padded bytes → &str (lossy: invalid UTF-8 → "").
pub fn cstr(raw: &[u8]) -> &str {
    let end = raw.iter().position(|&c| c == 0).unwrap_or(raw.len());
    core::str::from_utf8(&raw[..end]).unwrap_or("").trim()
}

const HEX: &[u8; 16] = b"0123456789abcdef";

/// Lower-case hex of `v` with exactly `digits` digits.
pub fn hex(v: u32, digits: usize) -> String {
    let mut s = String::with_capacity(digits);
    for i in (0..digits).rev() {
        s.push(HEX[((v >> (i * 4)) & 0xF) as usize] as char);
    }
    s
}

/// `vvvv:dddd`.
pub fn id_pair(a: u16, b: u16) -> String {
    let mut s = hex(a as u32, 4);
    s.push(':');
    s.push_str(&hex(b as u32, 4));
    s
}

/// PCI address `bb:dd.f`.
pub fn pci_slot(bus: u8, dev: u8, func: u8) -> String {
    let mut s = hex(bus as u32, 2);
    s.push(':');
    s.push_str(&hex(dev as u32, 2));
    s.push('.');
    s.push((b'0' + (func & 7)) as char);
    s
}

/// `aa:bb:cc:dd:ee:ff`.
pub fn mac(m: &[u8; 6]) -> String {
    let mut s = String::with_capacity(17);
    for (i, b) in m.iter().enumerate() {
        if i > 0 {
            s.push(':');
        }
        s.push_str(&hex(*b as u32, 2));
    }
    s
}

/// Dotted-quad IPv4.
pub fn ipv4(a: &[u8; 4]) -> String {
    alloc::format!("{}.{}.{}.{}", a[0], a[1], a[2], a[3])
}

/// BCD version `0x0210` → "2.1", `0x0300` → "3.0", `0x0320` → "3.2".
pub fn bcd_version(v: u16) -> String {
    let major = (v >> 8) as u8;
    let minor = ((v >> 4) & 0xF) as u8;
    let sub = (v & 0xF) as u8;
    let major_s = alloc::format!("{:x}", major);
    if sub != 0 {
        alloc::format!("{}.{}.{}", major_s, minor, sub)
    } else {
        alloc::format!("{}.{}", major_s, minor)
    }
}

/// Compare strings "naturally": runs of ASCII digits compare by value
/// ("disk2" < "disk10"), everything else by lower-cased character.
pub fn natural_cmp(a: &str, b: &str) -> Ordering {
    let (mut ai, mut bi) = (a.chars().peekable(), b.chars().peekable());
    loop {
        match (ai.peek().copied(), bi.peek().copied()) {
            (None, None) => return Ordering::Equal,
            (None, Some(_)) => return Ordering::Less,
            (Some(_), None) => return Ordering::Greater,
            (Some(x), Some(y)) if x.is_ascii_digit() && y.is_ascii_digit() => {
                let mut na: u128 = 0;
                let mut la = 0;
                while let Some(c) = ai.peek().copied().filter(|c| c.is_ascii_digit()) {
                    na = na.saturating_mul(10).saturating_add(c as u128 - '0' as u128);
                    la += 1;
                    ai.next();
                }
                let mut nb: u128 = 0;
                let mut lb = 0;
                while let Some(c) = bi.peek().copied().filter(|c| c.is_ascii_digit()) {
                    nb = nb.saturating_mul(10).saturating_add(c as u128 - '0' as u128);
                    lb += 1;
                    bi.next();
                }
                let o = na.cmp(&nb).then(la.cmp(&lb));
                if o != Ordering::Equal {
                    return o;
                }
            }
            (Some(x), Some(y)) => {
                let o = x.to_lowercase().cmp(y.to_lowercase());
                if o != Ordering::Equal {
                    return o;
                }
                ai.next();
                bi.next();
            }
        }
    }
}

/// Friendly name of a CPUID hypervisor signature ("" stays "").
pub fn hypervisor_name(sig: &str) -> &str {
    match sig {
        "TCGTCGTCGTCG" => "QEMU (TCG)",
        "KVMKVMKVM" => "KVM",
        "VMwareVMware" => "VMware",
        "Microsoft Hv" => "Hyper-V",
        "VBoxVBoxVBox" => "VirtualBox",
        "XenVMMXenVMM" => "Xen",
        "bhyve bhyve" => "bhyve",
        "ACRNACRNACRN" => "ACRN",
        "QNXQVMBSQG" => "QNX",
        " lrpepyh  vr" | "lrpepyh  vr" => "Parallels",
        _ => sig,
    }
}

/// Friendly CPU vendor for a CPUID vendor string.
pub fn cpu_vendor_name(sig: &str) -> &str {
    match sig {
        "GenuineIntel" => "Intel",
        "AuthenticAMD" => "AMD",
        "HygonGenuine" => "Hygon",
        "CentaurHauls" | "  Shanghai  " => "Zhaoxin / VIA",
        _ => sig,
    }
}
