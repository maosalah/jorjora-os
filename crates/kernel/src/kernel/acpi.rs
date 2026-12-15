//! ACPI static-table parsing (no AML interpreter).
//!
//! Locates the RSDP (EBDA first KiB, then the BIOS area 0xE0000..0xFFFFF),
//! validates it (v1 + v2 extended checksums), walks the XSDT (preferred, 64-bit
//! entries) or RSDT (32-bit entries), validates every table's checksum, and
//! decodes the tables the kernel actually needs:
//!
//! * **MADT** (`APIC`): local APIC address (+ 64-bit override), every LAPIC /
//!   x2APIC entry, every IO-APIC, every interrupt source override (ISO).
//! * **FADT** (`FACP`): SCI, SMI_CMD/ACPI_ENABLE, PM1a/PM1b control blocks
//!   (legacy fields or the extended GAS fields), the reset register, DSDT.
//! * **DSDT**: only the `\_S5_` package is extracted, by byte-pattern search
//!   (the common hobby-OS approach); everything else in AML is ignored.
//! * **HPET**: presence + base address.
//!
//! Everything is parsed once at boot (`init`) into an immutable [`AcpiInfo`]
//! that other subsystems read through [`info`] / [`find_table`]. All table
//! reads go through the bootloader's physical-memory window and are bounded by
//! the highest physical address the bootloader mapped, so a corrupt pointer
//! can't fault the kernel.

use alloc::vec::Vec;
use spin::Once;

/// One MADT processor entry (type 0 LAPIC or type 9 x2APIC).
#[derive(Clone, Copy, Debug)]
pub struct LapicEntry {
    pub acpi_uid: u32,
    pub apic_id: u32,
    /// Bit 0 = enabled, bit 1 = online-capable.
    pub flags: u32,
    pub x2apic: bool,
}

impl LapicEntry {
    /// Usable now, or may be brought online (ACPI 6.3 "online capable").
    pub fn usable(&self) -> bool {
        self.flags & 0b11 != 0
    }
}

#[derive(Clone, Copy, Debug)]
pub struct IoApicEntry {
    pub id: u8,
    pub address: u32,
    pub gsi_base: u32,
}

/// Interrupt source override: ISA IRQ `source` is delivered on `gsi`.
#[derive(Clone, Copy, Debug)]
pub struct IsoEntry {
    pub bus: u8,
    pub source: u8,
    pub gsi: u32,
    /// MPS INTI flags: bits 0-1 polarity, bits 2-3 trigger mode.
    pub flags: u16,
}

/// ACPI Generic Address Structure (the subset we can act on).
#[derive(Clone, Copy, Debug, Default)]
pub struct Gas {
    /// 0 = system memory, 1 = system I/O, 2 = PCI config space.
    pub space: u8,
    pub bit_width: u8,
    pub bit_offset: u8,
    pub access_size: u8,
    pub address: u64,
}

#[derive(Clone, Copy, Debug, Default)]
pub struct FadtInfo {
    pub revision: u8,
    pub sci_int: u16,
    pub smi_cmd: u32,
    pub acpi_enable: u8,
    pub acpi_disable: u8,
    /// I/O port of the PM1a control block (0 = absent).
    pub pm1a_cnt: u32,
    /// I/O port of the PM1b control block (0 = absent).
    pub pm1b_cnt: u32,
    pub pm1_cnt_len: u8,
    pub pm_tmr_blk: u32,
    pub flags: u32,
    /// Reset register (valid iff `reset_supported`).
    pub reset_reg: Gas,
    pub reset_value: u8,
    pub reset_supported: bool,
    /// Physical address of the DSDT (X_DSDT preferred).
    pub dsdt: u64,
}

/// FADT flag: RESET_REG_SUP.
const FADT_FLAG_RESET_REG_SUP: u32 = 1 << 10;
/// FADT flag: HW_REDUCED_ACPI (no PM1 blocks at all).
const FADT_FLAG_HW_REDUCED: u32 = 1 << 20;

#[derive(Clone, Copy, Debug)]
pub struct TableRef {
    pub signature: [u8; 4],
    pub phys: u64,
    pub len: u32,
    pub revision: u8,
    pub checksum_ok: bool,
}

/// Everything the kernel learned from the firmware's ACPI tables.
#[derive(Debug, Default)]
pub struct AcpiInfo {
    pub rsdp_phys: u64,
    pub rsdp_revision: u8,
    pub oem_id: [u8; 6],
    /// True if the root table used is the XSDT (else RSDT).
    pub uses_xsdt: bool,
    pub tables: Vec<TableRef>,
    pub lapic_address: u64,
    pub pcat_compat: bool,
    pub lapics: Vec<LapicEntry>,
    pub ioapics: Vec<IoApicEntry>,
    pub isos: Vec<IsoEntry>,
    pub fadt: Option<FadtInfo>,
    /// `\_S5_` sleep type values (SLP_TYPa, SLP_TYPb) from the DSDT.
    pub s5: Option<(u8, u8)>,
    pub hpet_address: Option<u64>,
}

static ACPI: Once<AcpiInfo> = Once::new();

/// Tables bigger than this are treated as corrupt (largest real DSDTs are a
/// few hundred KiB).
const MAX_TABLE_LEN: u32 = 4 * 1024 * 1024;

// ── Physical memory access ───────────────────────────────────────────────────

struct Phys {
    offset: u64,
    /// Exclusive upper bound of physical memory the bootloader mapped.
    limit: u64,
}

impl Phys {
    fn ok(&self, phys: u64, len: u64) -> bool {
        phys != 0 && phys.checked_add(len).map_or(false, |end| end <= self.limit)
    }
    /// Borrow `len` bytes at physical `phys`; None if outside the mapped window.
    fn bytes(&self, phys: u64, len: usize) -> Option<&'static [u8]> {
        if !self.ok(phys, len as u64) {
            return None;
        }
        Some(unsafe { core::slice::from_raw_parts((self.offset + phys) as *const u8, len) })
    }
}

fn rd_u16(b: &[u8], o: usize) -> u16 {
    u16::from_le_bytes([b[o], b[o + 1]])
}
fn rd_u32(b: &[u8], o: usize) -> u32 {
    u32::from_le_bytes([b[o], b[o + 1], b[o + 2], b[o + 3]])
}
fn rd_u64(b: &[u8], o: usize) -> u64 {
    (rd_u32(b, o) as u64) | ((rd_u32(b, o + 4) as u64) << 32)
}
fn checksum_ok(b: &[u8]) -> bool {
    b.iter().fold(0u8, |a, &x| a.wrapping_add(x)) == 0
}
fn rd_gas(b: &[u8], o: usize) -> Gas {
    Gas {
        space: b[o],
        bit_width: b[o + 1],
        bit_offset: b[o + 2],
        access_size: b[o + 3],
        address: rd_u64(b, o + 4),
    }
}

/// Map a whole SDT (header first, to learn its length). Returns the table
/// bytes and whether its checksum is valid.
fn map_sdt(p: &Phys, phys: u64) -> Option<(&'static [u8], bool)> {
    let hdr = p.bytes(phys, 36)?;
    let len = rd_u32(hdr, 4);
    if len < 36 || len > MAX_TABLE_LEN {
        return None;
    }
    let all = p.bytes(phys, len as usize)?;
    Some((all, checksum_ok(all)))
}

// ── RSDP discovery ───────────────────────────────────────────────────────────

fn scan_rsdp(p: &Phys, start: u64, len: u64) -> Option<u64> {
    let region = p.bytes(start, len as usize)?;
    let mut i = 0usize;
    while i + 20 <= region.len() {
        if &region[i..i + 8] == b"RSD PTR " && checksum_ok(&region[i..i + 20]) {
            let rev = region[i + 15];
            if rev >= 2 && i + 36 <= region.len() {
                let xlen = rd_u32(region, i + 20) as usize;
                if xlen >= 36 && i + xlen <= region.len() && !checksum_ok(&region[i..i + xlen]) {
                    crate::serial_println!("[acpi] RSDP at {:#x}: bad extended checksum, skipping", start + i as u64);
                    i += 16;
                    continue;
                }
            }
            return Some(start + i as u64);
        }
        i += 16;
    }
    None
}

fn find_rsdp(p: &Phys) -> Option<u64> {
    // UEFI boot: the loader passes the RSDP from the configuration table
    // (OVMF has no copy in the BIOS area).
    if let Some(a) = crate::kernel::handoff::rsdp() {
        return Some(a);
    }
    // EBDA segment pointer lives at physical 0x40E.
    if let Some(b) = p.bytes(0x40E, 2) {
        let ebda = (rd_u16(b, 0) as u64) << 4;
        if ebda >= 0x8_0000 && ebda < 0xA_0000 {
            if let Some(a) = scan_rsdp(p, ebda, 1024) {
                return Some(a);
            }
        }
    }
    scan_rsdp(p, 0xE_0000, 0x2_0000)
}

// ── Table decoders ───────────────────────────────────────────────────────────

fn parse_madt(t: &[u8], info: &mut AcpiInfo) {
    if t.len() < 44 {
        return;
    }
    info.lapic_address = rd_u32(t, 36) as u64;
    info.pcat_compat = rd_u32(t, 40) & 1 != 0;
    let mut off = 44usize;
    while off + 2 <= t.len() {
        let ty = t[off];
        let len = t[off + 1] as usize;
        if len < 2 || off + len > t.len() {
            break;
        }
        let e = &t[off..off + len];
        match ty {
            0 if len >= 8 => info.lapics.push(LapicEntry {
                acpi_uid: e[2] as u32,
                apic_id: e[3] as u32,
                flags: rd_u32(e, 4),
                x2apic: false,
            }),
            1 if len >= 12 => info.ioapics.push(IoApicEntry {
                id: e[2],
                address: rd_u32(e, 4),
                gsi_base: rd_u32(e, 8),
            }),
            2 if len >= 10 => info.isos.push(IsoEntry {
                bus: e[2],
                source: e[3],
                gsi: rd_u32(e, 4),
                flags: rd_u16(e, 8),
            }),
            5 if len >= 12 => info.lapic_address = rd_u64(e, 4),
            9 if len >= 16 => info.lapics.push(LapicEntry {
                acpi_uid: rd_u32(e, 12),
                apic_id: rd_u32(e, 4),
                flags: rd_u32(e, 8),
                x2apic: true,
            }),
            _ => {}
        }
        off += len;
    }
}

fn parse_fadt(t: &[u8]) -> FadtInfo {
    let len = t.len();
    let mut f = FadtInfo { revision: t[8], ..Default::default() };
    if len >= 116 {
        f.dsdt = rd_u32(t, 40) as u64;
        f.sci_int = rd_u16(t, 46);
        f.smi_cmd = rd_u32(t, 48);
        f.acpi_enable = t[52];
        f.acpi_disable = t[53];
        f.pm1a_cnt = rd_u32(t, 64);
        f.pm1b_cnt = rd_u32(t, 68);
        f.pm_tmr_blk = rd_u32(t, 76);
        f.pm1_cnt_len = t[89];
        f.flags = rd_u32(t, 112);
    }
    if len >= 129 {
        f.reset_reg = rd_gas(t, 116);
        f.reset_value = t[128];
        f.reset_supported = f.flags & FADT_FLAG_RESET_REG_SUP != 0 && f.reset_reg.address != 0;
    }
    if len >= 148 {
        let x_dsdt = rd_u64(t, 140);
        if x_dsdt != 0 {
            f.dsdt = x_dsdt;
        }
    }
    // Extended PM1 control blocks override the legacy ports when present and
    // in I/O space (memory-mapped PM1 is not supported here).
    if len >= 184 {
        let x = rd_gas(t, 172);
        if x.address != 0 && x.space == 1 && x.address <= 0xFFFF {
            f.pm1a_cnt = x.address as u32;
        }
    }
    if len >= 196 {
        let x = rd_gas(t, 184);
        if x.address != 0 && x.space == 1 && x.address <= 0xFFFF {
            f.pm1b_cnt = x.address as u32;
        }
    }
    f
}

/// Decode one AML package element that encodes a small integer.
/// Returns (value, bytes consumed).
fn aml_small_int(b: &[u8]) -> Option<(u8, usize)> {
    match *b.first()? {
        0x00 => Some((0, 1)),             // ZeroOp
        0x01 => Some((1, 1)),             // OneOp
        0xFF => Some((0xFF, 1)),          // OnesOp
        0x0A => Some((*b.get(1)?, 2)),    // BytePrefix
        0x0B => Some((*b.get(1)?, 3)),    // WordPrefix (low byte)
        0x0C => Some((*b.get(1)?, 5)),    // DWordPrefix (low byte)
        _ => None,
    }
}

/// Find `Name(_S5_, Package(){ SLP_TYPa, SLP_TYPb, ... })` in AML bytes by
/// pattern: `08 [5C] '_S5_' 12 <PkgLength> <NumElements> <elem> <elem>`.
fn find_s5(aml: &[u8]) -> Option<(u8, u8)> {
    let mut i = 0usize;
    while i + 4 <= aml.len() {
        if &aml[i..i + 4] == b"_S5_" {
            let name_op = i >= 1 && (aml[i - 1] == 0x08 || (i >= 2 && aml[i - 1] == 0x5C && aml[i - 2] == 0x08));
            if name_op && aml.get(i + 4) == Some(&0x12) {
                let mut j = i + 5;
                let lead = *aml.get(j)?;
                j += 1 + ((lead >> 6) as usize); // PkgLength byte count
                j += 1; // NumElements
                let (a, n) = aml_small_int(aml.get(j..)?)?;
                j += n;
                let (b, _) = aml_small_int(aml.get(j..)?).unwrap_or((0, 0));
                return Some((a & 0x7, b & 0x7));
            }
        }
        i += 1;
    }
    None
}

// ── Init / public API ────────────────────────────────────────────────────────

/// Parse the firmware ACPI tables. `max_phys` is the exclusive upper bound of
/// the bootloader's physical-memory mapping. Idempotent; call after the
/// memory manager (phys offset) and heap are up.
pub fn init(max_phys: u64) {
    ACPI.call_once(|| {
        let p = Phys { offset: crate::kernel::memory::get_phys_offset(), limit: max_phys };
        if !self_test() {
            crate::serial_println!("[acpi] WARNING: \\_S5 AML matcher self-test failed");
        }
        let info = parse_all(&p);
        log_summary(&info);
        info
    });
}

fn parse_all(p: &Phys) -> AcpiInfo {
    let mut info = AcpiInfo::default();
    if p.offset == 0 {
        crate::serial_println!("[acpi] no physical-memory window; ACPI unavailable");
        return info;
    }
    let rsdp = match find_rsdp(p) {
        Some(a) => a,
        None => {
            crate::serial_println!("[acpi] RSDP not found; ACPI unavailable");
            return info;
        }
    };
    let r = match p.bytes(rsdp, 36) {
        Some(r) => r,
        None => return info,
    };
    info.rsdp_phys = rsdp;
    info.rsdp_revision = r[15];
    info.oem_id.copy_from_slice(&r[9..15]);

    // Prefer the XSDT (ACPI 2.0+) when present and valid; else the RSDT.
    let mut entries: Vec<u64> = Vec::new();
    let xsdt = if r[15] >= 2 { rd_u64(r, 24) } else { 0 };
    let mut root_ok = false;
    if xsdt != 0 {
        match map_sdt(p, xsdt) {
            Some((t, true)) if &t[0..4] == b"XSDT" => {
                let mut o = 36;
                while o + 8 <= t.len() {
                    entries.push(rd_u64(t, o));
                    o += 8;
                }
                info.uses_xsdt = true;
                root_ok = true;
            }
            _ => crate::serial_println!("[acpi] XSDT at {:#x} invalid; falling back to RSDT", xsdt),
        }
    }
    if !root_ok {
        let rsdt = rd_u32(r, 16) as u64;
        match map_sdt(p, rsdt) {
            // A-4 fix: the length is the header field at offset 4 (map_sdt),
            // not the signature at offset 0.
            Some((t, true)) if &t[0..4] == b"RSDT" => {
                let mut o = 36;
                while o + 4 <= t.len() {
                    entries.push(rd_u32(t, o) as u64);
                    o += 4;
                }
            }
            _ => {
                crate::serial_println!("[acpi] RSDT at {:#x} invalid (signature/length/checksum)", rsdt);
                return info;
            }
        }
    }

    for phys in entries {
        let (t, ok) = match map_sdt(p, phys) {
            Some(x) => x,
            None => {
                crate::serial_println!("[acpi] table pointer {:#x} unmappable; skipped", phys);
                continue;
            }
        };
        let mut sig = [0u8; 4];
        sig.copy_from_slice(&t[0..4]);
        info.tables.push(TableRef { signature: sig, phys, len: t.len() as u32, revision: t[8], checksum_ok: ok });
        if !ok {
            crate::serial_println!(
                "[acpi] table {} at {:#x}: checksum mismatch; ignored",
                core::str::from_utf8(&sig).unwrap_or("????"), phys
            );
            continue;
        }
        match &sig {
            b"APIC" => parse_madt(t, &mut info),
            b"FACP" => info.fadt = Some(parse_fadt(t)),
            b"HPET" if t.len() >= 52 => info.hpet_address = Some(rd_u64(t, 44)),
            _ => {}
        }
    }

    // DSDT: referenced from the FADT, not listed in the root table.
    if let Some(dsdt) = info.fadt.map(|f| f.dsdt).filter(|&d| d != 0) {
        match map_sdt(p, dsdt) {
            Some((t, ok)) if &t[0..4] == b"DSDT" => {
                info.tables.push(TableRef { signature: *b"DSDT", phys: dsdt, len: t.len() as u32, revision: t[8], checksum_ok: ok });
                if ok {
                    info.s5 = find_s5(&t[36..]);
                } else {
                    crate::serial_println!("[acpi] DSDT checksum mismatch; \\_S5 not trusted");
                }
            }
            _ => crate::serial_println!("[acpi] DSDT at {:#x} unreadable", dsdt),
        }
    }
    info
}

fn log_summary(info: &AcpiInfo) {
    if info.rsdp_phys == 0 {
        return;
    }
    let oem = core::str::from_utf8(&info.oem_id).unwrap_or("?").trim_end();
    crate::serial_println!(
        "[acpi] RSDP@{:#x} rev={} oem=\"{}\" root={} tables={}",
        info.rsdp_phys, info.rsdp_revision, oem,
        if info.uses_xsdt { "XSDT" } else { "RSDT" }, info.tables.len()
    );
    for t in info.tables.iter() {
        crate::serial_println!(
            "[acpi]   {} @{:#x} len={} rev={} checksum={}",
            core::str::from_utf8(&t.signature).unwrap_or("????"), t.phys, t.len, t.revision,
            if t.checksum_ok { "ok" } else { "BAD" }
        );
    }
    let usable = info.lapics.iter().filter(|l| l.usable()).count();
    crate::serial_println!(
        "[acpi] MADT: lapic@{:#x} cpus={}/{} ioapics={} isos={} pcat={}",
        info.lapic_address, usable, info.lapics.len(), info.ioapics.len(), info.isos.len(), info.pcat_compat
    );
    for io in info.ioapics.iter() {
        crate::serial_println!("[acpi]   IOAPIC id={} @{:#x} gsi_base={}", io.id, io.address, io.gsi_base);
    }
    for iso in info.isos.iter() {
        crate::serial_println!("[acpi]   ISO irq{} -> gsi{} flags={:#x}", iso.source, iso.gsi, iso.flags);
    }
    match info.fadt {
        Some(f) => crate::serial_println!(
            "[acpi] FADT rev={} sci={} smi_cmd={:#x} pm1a_cnt={:#x} pm1b_cnt={:#x} reset={} hw_reduced={}",
            f.revision, f.sci_int, f.smi_cmd, f.pm1a_cnt, f.pm1b_cnt,
            if f.reset_supported { "yes" } else { "no" },
            f.flags & FADT_FLAG_HW_REDUCED != 0
        ),
        None => crate::serial_println!("[acpi] no FADT"),
    }
    if let Some(f) = info.fadt.filter(|f| f.reset_supported) {
        crate::serial_println!(
            "[acpi]   reset_reg space={} addr={:#x} value={:#x}",
            f.reset_reg.space, f.reset_reg.address, f.reset_value
        );
    }
    match info.s5 {
        Some((a, b)) => crate::serial_println!("[acpi] \\_S5: SLP_TYPa={} SLP_TYPb={}", a, b),
        None => crate::serial_println!("[acpi] \\_S5 not found in DSDT (S5 power-off falls back)"),
    }
    match info.hpet_address {
        Some(a) => crate::serial_println!("[acpi] HPET present @{:#x}", a),
        None => crate::serial_println!("[acpi] no HPET table"),
    }
}

/// Parsed ACPI data, or None before `init` (or if ACPI was not found — then
/// an empty `AcpiInfo` with `rsdp_phys == 0` is returned instead).
pub fn info() -> Option<&'static AcpiInfo> {
    ACPI.get()
}

/// True if a checksum-valid table with this signature was found.
pub fn has_table(sig: &[u8; 4]) -> bool {
    find_table(sig).is_some()
}

/// Locate a checksum-valid table by signature: `(phys, len)`.
pub fn find_table(sig: &[u8; 4]) -> Option<(u64, u32)> {
    info()?.tables.iter().find(|t| &t.signature == sig && t.checksum_ok).map(|t| (t.phys, t.len))
}

/// APIC IDs of all *enabled* processors in the MADT (BSP included).
/// Online-capable-but-disabled entries (hot-plug slots) are excluded.
pub fn cpu_apic_ids() -> Vec<u32> {
    info().map(|i| i.lapics.iter().filter(|l| l.flags & 1 != 0).map(|l| l.apic_id).collect()).unwrap_or_default()
}

pub fn fadt() -> Option<FadtInfo> {
    info()?.fadt
}

pub fn s5_sleep_type() -> Option<(u8, u8)> {
    info()?.s5
}

/// Pack a short summary for userland (`SYS_ACPI_INFO`): 8 little-endian u32s:
/// [rev, flags(bit0 xsdt, bit1 fadt, bit2 s5, bit3 hpet, bit4 reset_reg),
///  cpus, ioapics, isos, sci, pm1a_cnt, table_count].
pub fn summary_words() -> [u32; 8] {
    let i = match info() {
        Some(i) if i.rsdp_phys != 0 => i,
        _ => return [0; 8],
    };
    let mut flags = 0u32;
    if i.uses_xsdt { flags |= 1; }
    if i.fadt.is_some() { flags |= 2; }
    if i.s5.is_some() { flags |= 4; }
    if i.hpet_address.is_some() { flags |= 8; }
    if i.fadt.map_or(false, |f| f.reset_supported) { flags |= 16; }
    [
        i.rsdp_revision as u32,
        flags,
        i.lapics.iter().filter(|l| l.usable()).count() as u32,
        i.ioapics.len() as u32,
        i.isos.len() as u32,
        i.fadt.map_or(0, |f| f.sci_int as u32),
        i.fadt.map_or(0, |f| f.pm1a_cnt),
        i.tables.len() as u32,
    ]
}

/// Unit check of the `\_S5_` matcher on synthetic AML (used by test_mode).
pub fn self_test() -> bool {
    // Name(\_S5_, Package(4){ 0x05, 0x05, 0, 0 })
    let a = [0x08, 0x5C, b'_', b'S', b'5', b'_', 0x12, 0x0A, 0x04, 0x0A, 0x05, 0x0A, 0x05, 0x00, 0x00];
    // Name(_S5_, Package(4){ Zero, Zero, Zero, Zero })  (QEMU)
    let b = [0x08, b'_', b'S', b'5', b'_', 0x12, 0x06, 0x04, 0x00, 0x00, 0x00, 0x00];
    find_s5(&a) == Some((5, 5)) && find_s5(&b) == Some((0, 0)) && find_s5(b"xx_S5_yy").is_none()
}
