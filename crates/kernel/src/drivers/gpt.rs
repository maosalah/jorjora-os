//! Partition-table parsing: GPT (UEFI spec ch. 5) with an MBR fallback.
//!
//! GPT: LBA 0 must hold a protective MBR (a type-0xEE entry); LBA 1 holds the
//! primary header ("EFI PART", header CRC32 over `header_size` bytes with the
//! CRC field zeroed), whose partition-entry array CRC32 is checked too. If the
//! primary header is damaged the backup header (its `alternate_lba`, or the
//! last sector) is tried. Partitions are returned as `blockdev::Partition`s
//! named `<disk>p<n>` (n = 1-based entry index).
//!
//! MBR: the four primary entries (extended/logical partitions are not walked).

use alloc::format;
use alloc::string::String;
use alloc::sync::Arc;
use alloc::vec;
use alloc::vec::Vec;

use crate::drivers::blockdev::{BlockDevice, Partition, SECTOR_SIZE};
use crate::servers::mikrofs::crc32;

/// Upper bound on the entry array we read (128 entries × 128 B = 32 sectors is
/// the norm; allow some slack, refuse absurd headers).
const MAX_ENTRY_BYTES: usize = 64 * 1024;

fn le16(b: &[u8], o: usize) -> u16 {
    u16::from_le_bytes([b[o], b[o + 1]])
}
fn le32(b: &[u8], o: usize) -> u32 {
    u32::from_le_bytes([b[o], b[o + 1], b[o + 2], b[o + 3]])
}
fn le64(b: &[u8], o: usize) -> u64 {
    (le32(b, o) as u64) | ((le32(b, o + 4) as u64) << 32)
}

/// GUID in its on-disk (mixed-endian) layout → canonical text.
pub fn guid_to_string(g: &[u8]) -> String {
    format!(
        "{:08X}-{:04X}-{:04X}-{:02X}{:02X}-{:02X}{:02X}{:02X}{:02X}{:02X}{:02X}",
        le32(g, 0), le16(g, 4), le16(g, 6), g[8], g[9], g[10], g[11], g[12], g[13], g[14], g[15]
    )
}

fn gpt_type_name(guid: &str) -> &'static str {
    match guid {
        "C12A7328-F81F-11D2-BA4B-00A0C93EC93B" => "EFI System",
        "EBD0A0A2-B9E5-4433-87C0-68B6B72699C7" => "Basic data",
        "0FC63DAF-8483-4772-8E79-3D69D8477DE4" => "Linux filesystem",
        "0657FD6D-A4AB-43C4-84E5-0933C84B4F4F" => "Linux swap",
        "21686148-6449-6E6F-744E-656564454649" => "BIOS boot",
        "48465300-0000-11AA-AA11-00306543ECAC" => "Apple HFS+",
        "7C3457EF-0000-11AA-AA11-00306543ECAC" => "Apple APFS",
        "E3C9E316-0B5C-4DB8-817D-F92DF00215AE" => "Microsoft reserved",
        _ => "GPT partition",
    }
}

fn mbr_type_name(t: u8) -> &'static str {
    match t {
        0x01 => "FAT12",
        0x04 | 0x06 | 0x0E => "FAT16",
        0x0B | 0x0C => "FAT32",
        0x07 => "NTFS/exFAT",
        0x83 => "Linux",
        0x82 => "Linux swap",
        0xEF => "EFI System (MBR)",
        _ => "MBR partition",
    }
}

fn read(dev: &Arc<dyn BlockDevice>, lba: u64, count: usize) -> Option<Vec<u8>> {
    let mut buf = vec![0u8; count * SECTOR_SIZE];
    dev.read_sectors(lba, count, &mut buf).ok()?;
    Some(buf)
}

/// Parse and validate a GPT header at `lba`; returns the partitions.
fn parse_gpt_at(dev: &Arc<dyn BlockDevice>, lba: u64) -> Option<Vec<Partition>> {
    let total = dev.sector_count();
    let hdr = read(dev, lba, 1)?;
    if &hdr[0..8] != b"EFI PART" {
        return None;
    }
    let hsize = le32(&hdr, 12) as usize;
    if hsize < 92 || hsize > SECTOR_SIZE {
        return None;
    }
    let mut h = hdr[..hsize].to_vec();
    let want = le32(&h, 16);
    h[16..20].fill(0);
    if crc32(&h) != want {
        crate::serial_println!("[gpt] {}: header CRC mismatch at LBA {}", dev.name(), lba);
        return None;
    }
    if le64(&hdr, 24) != lba {
        return None; // my_lba must point at itself
    }
    let first_usable = le64(&hdr, 40);
    let last_usable = le64(&hdr, 48);
    let entries_lba = le64(&hdr, 72);
    let n_entries = le32(&hdr, 80) as usize;
    let entry_size = le32(&hdr, 84) as usize;
    let entries_crc = le32(&hdr, 88);
    if entry_size < 128 || entry_size % 8 != 0 || n_entries == 0 {
        return None;
    }
    let bytes = n_entries.checked_mul(entry_size)?;
    if bytes > MAX_ENTRY_BYTES || last_usable >= total || first_usable > last_usable {
        return None;
    }
    let secs = (bytes + SECTOR_SIZE - 1) / SECTOR_SIZE;
    if entries_lba.checked_add(secs as u64)? > total {
        return None;
    }
    let arr = read(dev, entries_lba, secs)?;
    if crc32(&arr[..bytes]) != entries_crc {
        crate::serial_println!("[gpt] {}: entry array CRC mismatch", dev.name());
        return None;
    }
    let mut out = Vec::new();
    for i in 0..n_entries {
        let e = &arr[i * entry_size..(i + 1) * entry_size];
        if e[0..16].iter().all(|&b| b == 0) {
            continue; // unused entry
        }
        let start = le64(e, 32);
        let end = le64(e, 40); // inclusive
        if start < first_usable || end > last_usable || end < start {
            crate::serial_println!("[gpt] {}: entry {} out of bounds, skipped", dev.name(), i + 1);
            continue;
        }
        let tguid = guid_to_string(&e[0..16]);
        let mut label = String::new();
        for k in 0..36 {
            let c = le16(e, 56 + k * 2);
            if c == 0 {
                break;
            }
            label.push(char::from_u32(c as u32).unwrap_or('?'));
        }
        let name = format!("{}p{}", dev.name(), i + 1);
        out.push(Partition::new(name, dev.clone(), start, end - start + 1, String::from(gpt_type_name(&tguid)), label));
    }
    Some(out)
}

/// Scan a whole disk for a partition table.
pub fn scan(dev: &Arc<dyn BlockDevice>) -> Vec<Partition> {
    let total = dev.sector_count();
    if total < 3 || dev.sector_size() as usize != SECTOR_SIZE {
        return Vec::new();
    }
    let mbr = match read(dev, 0, 1) {
        Some(b) => b,
        None => return Vec::new(),
    };
    if mbr[510] != 0x55 || mbr[511] != 0xAA {
        return Vec::new();
    }
    let protective = (0..4).any(|i| mbr[0x1BE + i * 16 + 4] == 0xEE);
    if protective {
        if let Some(p) = parse_gpt_at(dev, 1) {
            crate::serial_println!("[gpt] {}: GPT, {} partition(s)", dev.name(), p.len());
            return p;
        }
        // Primary damaged: try the backup header in the last sector.
        if let Some(p) = parse_gpt_at(dev, total - 1) {
            crate::serial_println!("[gpt] {}: primary GPT bad, using backup ({} partitions)", dev.name(), p.len());
            return p;
        }
        crate::serial_println!("[gpt] {}: protective MBR but no valid GPT", dev.name());
        return Vec::new();
    }
    // Plain MBR.
    let mut out = Vec::new();
    for i in 0..4 {
        let e = &mbr[0x1BE + i * 16..0x1BE + (i + 1) * 16];
        let ptype = e[4];
        let start = le32(e, 8) as u64;
        let count = le32(e, 12) as u64;
        if ptype == 0 || count == 0 || start == 0 {
            continue;
        }
        if matches!(ptype, 0x05 | 0x0F | 0x85) {
            continue; // extended container: logical partitions not supported
        }
        if start + count > total {
            continue; // garbage / not a partition table
        }
        if e[0] != 0x00 && e[0] != 0x80 {
            continue; // invalid boot flag → probably not an MBR at all
        }
        let name = format!("{}p{}", dev.name(), i + 1);
        out.push(Partition::new(name, dev.clone(), start, count, String::from(mbr_type_name(ptype)), String::new()));
    }
    if !out.is_empty() {
        crate::serial_println!("[gpt] {}: MBR, {} partition(s)", dev.name(), out.len());
    }
    out
}

// ── Writing a partition table ───────────────────────────────────────────────

/// "Basic data" (EBD0A0A2-B9E5-4433-87C0-68B6B72699C7) in on-disk byte order.
const BASIC_DATA_GUID: [u8; 16] = [
    0xA2, 0xA0, 0xD0, 0xEB, 0xE5, 0xB9, 0x33, 0x44, 0x87, 0xC0, 0x68, 0xB6, 0xB7, 0x26, 0x99, 0xC7,
];
const GPT_ENTRIES: usize = 128;
const GPT_ENTRY_SIZE: usize = 128;
const GPT_ARRAY_SECTORS: u64 = (GPT_ENTRIES * GPT_ENTRY_SIZE / SECTOR_SIZE) as u64; // 32

/// Partition scheme found on a disk (no full validation; for display).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Scheme {
    None,
    Mbr,
    Gpt,
}

/// What kind of partition table `dev` carries.
pub fn scheme(dev: &Arc<dyn BlockDevice>) -> Scheme {
    let Some(mbr) = read(dev, 0, 1) else { return Scheme::None };
    if mbr[510] != 0x55 || mbr[511] != 0xAA {
        return Scheme::None;
    }
    if (0..4).any(|i| mbr[0x1BE + i * 16 + 4] == 0xEE) {
        return Scheme::Gpt;
    }
    if !scan(dev).is_empty() {
        return Scheme::Mbr;
    }
    Scheme::None
}

/// A random version-4 GUID in on-disk layout.
fn random_guid() -> [u8; 16] {
    let mut g = [0u8; 16];
    crate::kernel::rng::fill(&mut g);
    g[7] = (g[7] & 0x0F) | 0x40; // version 4 (time_hi_and_version is little-endian)
    g[8] = (g[8] & 0x3F) | 0x80; // RFC 4122 variant
    g
}

/// The (first, last) LBA of each of `count` equal partitions on a disk of
/// `total` sectors, 1 MiB aligned when the disk is big enough. Pure.
pub fn equal_layout(total: u64, count: usize) -> Option<Vec<(u64, u64)>> {
    if count == 0 || count > 4 || total < 34 + 34 + 64 {
        return None;
    }
    let first_usable = 34u64;
    let last_usable = total - 34; // inclusive
    let align: u64 = if total >= 64 * 2048 { 2048 } else { 8 };
    let start0 = (first_usable + align - 1) / align * align;
    if start0 > last_usable {
        return None;
    }
    let span = last_usable + 1 - start0;
    let each = span / count as u64 / align * align;
    if each < 64 {
        return None;
    }
    let mut out = Vec::new();
    for i in 0..count as u64 {
        let s = start0 + i * each;
        let e = if i + 1 == count as u64 { last_usable } else { s + each - 1 };
        out.push((s, e));
    }
    Some(out)
}

fn gpt_header(total: u64, my_lba: u64, alt_lba: u64, entries_lba: u64, disk_guid: &[u8; 16], array_crc: u32) -> Vec<u8> {
    let mut h = vec![0u8; SECTOR_SIZE];
    h[0..8].copy_from_slice(b"EFI PART");
    h[8..12].copy_from_slice(&0x0001_0000u32.to_le_bytes());
    h[12..16].copy_from_slice(&92u32.to_le_bytes());
    h[24..32].copy_from_slice(&my_lba.to_le_bytes());
    h[32..40].copy_from_slice(&alt_lba.to_le_bytes());
    h[40..48].copy_from_slice(&34u64.to_le_bytes());
    h[48..56].copy_from_slice(&(total - 34).to_le_bytes());
    h[56..72].copy_from_slice(disk_guid);
    h[72..80].copy_from_slice(&entries_lba.to_le_bytes());
    h[80..84].copy_from_slice(&(GPT_ENTRIES as u32).to_le_bytes());
    h[84..88].copy_from_slice(&(GPT_ENTRY_SIZE as u32).to_le_bytes());
    h[88..92].copy_from_slice(&array_crc.to_le_bytes());
    let crc = crc32(&h[..92]);
    h[16..20].copy_from_slice(&crc.to_le_bytes());
    h
}

/// Write a fresh GPT (protective MBR, primary + backup header and entry
/// array) describing `parts` = (first, last, name) as "Basic data"
/// partitions. The first 64 sectors of every new partition are zeroed so a
/// stale filesystem at the same offset is not picked up. Writes the
/// protective MBR last and flushes.
pub fn write_gpt(dev: &Arc<dyn BlockDevice>, parts: &[(u64, u64, String)]) -> Result<(), &'static str> {
    let total = dev.sector_count();
    if dev.sector_size() as usize != SECTOR_SIZE || total < 34 + 34 + 64 {
        return Err("disk too small for GPT");
    }
    if dev.read_only() {
        return Err("read-only device");
    }
    let mut array = vec![0u8; GPT_ENTRIES * GPT_ENTRY_SIZE];
    for (i, (s, e, name)) in parts.iter().enumerate().take(GPT_ENTRIES) {
        if *s < 34 || *e > total - 34 || e < s {
            return Err("partition outside the usable area");
        }
        let ent = &mut array[i * GPT_ENTRY_SIZE..(i + 1) * GPT_ENTRY_SIZE];
        ent[0..16].copy_from_slice(&BASIC_DATA_GUID);
        ent[16..32].copy_from_slice(&random_guid());
        ent[32..40].copy_from_slice(&s.to_le_bytes());
        ent[40..48].copy_from_slice(&e.to_le_bytes());
        for (k, c) in name.encode_utf16().take(36).enumerate() {
            ent[56 + k * 2..58 + k * 2].copy_from_slice(&c.to_le_bytes());
        }
    }
    let array_crc = crc32(&array);
    let disk_guid = random_guid();
    let w = |lba: u64, data: &[u8]| -> Result<(), &'static str> {
        dev.write_sectors(lba, data.len() / SECTOR_SIZE, data).map_err(|e| e.as_str())
    };
    // Old table first out of the way (a crash mid-way leaves no table rather
    // than a half-written one): MBR + primary header.
    w(0, &[0u8; SECTOR_SIZE * 2])?;
    let zeros = vec![0u8; 64 * SECTOR_SIZE];
    for (s, e, _) in parts {
        let n = (e - s + 1).min(64) as usize;
        w(*s, &zeros[..n * SECTOR_SIZE])?;
    }
    let backup_entries = total - 1 - GPT_ARRAY_SECTORS;
    w(backup_entries, &array)?;
    w(total - 1, &gpt_header(total, total - 1, 1, backup_entries, &disk_guid, array_crc))?;
    w(2, &array)?;
    w(1, &gpt_header(total, 1, total - 1, 2, &disk_guid, array_crc))?;
    let mut mbr = vec![0u8; SECTOR_SIZE];
    let e = &mut mbr[0x1BE..0x1CE];
    e[1..4].copy_from_slice(&[0x00, 0x02, 0x00]); // CHS 0/0/2
    e[4] = 0xEE;
    e[5..8].copy_from_slice(&[0xFF, 0xFF, 0xFF]);
    e[8..12].copy_from_slice(&1u32.to_le_bytes());
    e[12..16].copy_from_slice(&((total - 1).min(u32::MAX as u64) as u32).to_le_bytes());
    mbr[510] = 0x55;
    mbr[511] = 0xAA;
    w(0, &mbr)?;
    dev.flush().map_err(|e| e.as_str())?;
    crate::serial_println!("[gpt] {}: wrote GPT with {} partition(s)", dev.name(), parts.len());
    Ok(())
}
