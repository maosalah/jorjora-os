//! Read-only FAT12/FAT16/FAT32 filesystem driver over a `BlockDevice`.
//!
//! Scope: everything needed to read an EFI System Partition or a USB-style
//! volume — BPB parsing (FAT type decided by cluster count, as the spec
//! requires), the fixed FAT12/16 root directory and cluster-chained
//! directories, VFAT long file names (UTF-16 with checksum validation, falling
//! back to the 8.3 name with the NT lowercase flags), volume labels, file
//! reads (contiguous cluster runs are coalesced into multi-sector reads), and
//! DOS timestamps converted to Unix time. Writing is not supported.
//!
//! FAT sectors are read on demand through a one-sector cache, so even a large
//! FAT32 table is never held in RAM.

use alloc::string::String;
use alloc::sync::Arc;
use alloc::vec;
use alloc::vec::Vec;
use spin::Mutex;

use crate::drivers::blockdev::{BlockDevice, SECTOR_SIZE};

const ATTR_RO: u8 = 0x01;
const ATTR_HIDDEN: u8 = 0x02;
const ATTR_SYSTEM: u8 = 0x04;
const ATTR_VOLUME: u8 = 0x08;
const ATTR_DIR: u8 = 0x10;
const ATTR_LFN: u8 = 0x0F;

/// Upper bound on clusters walked in one chain (cycle guard is separate).
const MAX_DIR_ENTRIES: usize = 65536;

#[derive(Debug, Clone)]
pub struct FatEntry {
    pub name: String,
    pub short_name: String,
    pub is_dir: bool,
    pub size: u32,
    pub first_cluster: u32,
    pub attr: u8,
    /// Last-modified time, Unix seconds (0 if unset).
    pub mtime: u64,
}

impl FatEntry {
    pub fn read_only(&self) -> bool {
        self.attr & ATTR_RO != 0
    }
    pub fn hidden(&self) -> bool {
        self.attr & (ATTR_HIDDEN | ATTR_SYSTEM) != 0
    }
}

/// Where a directory's entries live.
#[derive(Clone, Copy)]
enum DirLoc {
    /// FAT12/16 fixed root directory region.
    FixedRoot,
    Cluster(u32),
}

pub struct FatVolume {
    dev: Arc<dyn BlockDevice>,
    bits: u8,
    sec_per_clus: u32,
    fat_start: u64,
    fat_sectors: u64,
    root_start: u64,
    root_sectors: u64,
    data_start: u64,
    clusters: u32,
    root_cluster: u32,
    label: String,
    fat_cache: Mutex<(u64, [u8; SECTOR_SIZE])>,
}

fn le16(b: &[u8], o: usize) -> u16 {
    u16::from_le_bytes([b[o], b[o + 1]])
}
fn le32(b: &[u8], o: usize) -> u32 {
    u32::from_le_bytes([b[o], b[o + 1], b[o + 2], b[o + 3]])
}

fn trim_label(b: &[u8]) -> String {
    let s: String = b.iter().map(|&c| if (0x20..0x7F).contains(&c) { c as char } else { ' ' }).collect();
    let t = s.trim_end();
    if t == "NO NAME" {
        String::new()
    } else {
        String::from(t)
    }
}

/// Days since 1970-01-01 for a civil date (Howard Hinnant's algorithm).
fn days_from_civil(y: i64, m: i64, d: i64) -> i64 {
    let y = if m <= 2 { y - 1 } else { y };
    let era = if y >= 0 { y } else { y - 399 } / 400;
    let yoe = y - era * 400;
    let mp = (m + 9) % 12;
    let doy = (153 * mp + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146097 + doe - 719468
}

fn dos_to_unix(date: u16, time: u16) -> u64 {
    if date == 0 {
        return 0;
    }
    let y = 1980 + (date >> 9) as i64;
    let m = ((date >> 5) & 0xF).clamp(1, 12) as i64;
    let d = (date & 0x1F).max(1) as i64;
    let secs = ((time >> 11) as i64) * 3600 + (((time >> 5) & 0x3F) as i64) * 60 + ((time & 0x1F) as i64) * 2;
    (days_from_civil(y, m, d) * 86400 + secs).max(0) as u64
}

/// 8.3 name from a raw directory entry, honouring the NT lowercase flags.
fn short_name(e: &[u8]) -> String {
    let lower_base = e[12] & 0x08 != 0;
    let lower_ext = e[12] & 0x10 != 0;
    let mut base: String = e[0..8].iter().map(|&c| c as char).collect::<String>().trim_end().into();
    if e[0] == 0x05 {
        base.replace_range(0..1, "\u{E5}");
    }
    let ext: String = e[8..11].iter().map(|&c| c as char).collect::<String>().trim_end().into();
    let base = if lower_base { base.to_lowercase() } else { base };
    let ext = if lower_ext { ext.to_lowercase() } else { ext };
    if ext.is_empty() {
        base
    } else {
        alloc::format!("{}.{}", base, ext)
    }
}

fn lfn_checksum(e: &[u8]) -> u8 {
    let mut sum: u8 = 0;
    for &c in &e[0..11] {
        sum = ((sum & 1) << 7).wrapping_add(sum >> 1).wrapping_add(c);
    }
    sum
}

impl FatVolume {
    /// Probe `dev` for a FAT boot sector. None if it is not FAT (or unsupported).
    pub fn open(dev: Arc<dyn BlockDevice>) -> Option<FatVolume> {
        if dev.sector_size() as usize != SECTOR_SIZE || dev.sector_count() < 16 {
            return None;
        }
        let mut bs = [0u8; SECTOR_SIZE];
        dev.read_sectors(0, 1, &mut bs).ok()?;
        if bs[510] != 0x55 || bs[511] != 0xAA {
            return None;
        }
        if bs[0] != 0xEB && bs[0] != 0xE9 {
            return None; // no x86 jump: not a BPB
        }
        let bps = le16(&bs, 11) as usize;
        let spc = bs[13] as u32;
        let reserved = le16(&bs, 14) as u64;
        let nfats = bs[16] as u64;
        let root_entries = le16(&bs, 17) as u64;
        let tot16 = le16(&bs, 19) as u64;
        let fatsz16 = le16(&bs, 22) as u64;
        let tot32 = le32(&bs, 32) as u64;
        let fatsz32 = le32(&bs, 36) as u64;
        if bps != SECTOR_SIZE || spc == 0 || !spc.is_power_of_two() || reserved == 0 || nfats == 0 {
            return None;
        }
        let fat_sectors = if fatsz16 != 0 { fatsz16 } else { fatsz32 };
        let total = if tot16 != 0 { tot16 } else { tot32 };
        if fat_sectors == 0 || total == 0 || total > dev.sector_count() {
            return None;
        }
        let root_sectors = (root_entries * 32 + SECTOR_SIZE as u64 - 1) / SECTOR_SIZE as u64;
        let fat_start = reserved;
        let root_start = fat_start + nfats * fat_sectors;
        let data_start = root_start + root_sectors;
        if data_start >= total {
            return None;
        }
        let clusters = ((total - data_start) / spc as u64) as u32;
        let bits = if clusters < 4085 {
            12
        } else if clusters < 65525 {
            16
        } else {
            32
        };
        if bits == 32 && (fatsz16 != 0 || root_entries != 0) {
            return None; // inconsistent FAT32 BPB
        }
        let (root_cluster, label_off) = if bits == 32 { (le32(&bs, 44) & 0x0FFF_FFFF, 71) } else { (0, 43) };
        let ext_sig = if bits == 32 { bs[66] } else { bs[38] };
        let mut label = if ext_sig == 0x29 { trim_label(&bs[label_off..label_off + 11]) } else { String::new() };
        let mut vol = FatVolume {
            dev,
            bits,
            sec_per_clus: spc,
            fat_start,
            fat_sectors,
            root_start,
            root_sectors,
            data_start,
            clusters,
            root_cluster,
            label: String::new(),
            fat_cache: Mutex::new((u64::MAX, [0u8; SECTOR_SIZE])),
        };
        if bits == 32 && (root_cluster < 2 || root_cluster >= clusters + 2) {
            return None;
        }
        // The volume-label directory entry wins over the BPB copy.
        if let Ok(l) = vol.find_volume_label() {
            if !l.is_empty() {
                label = l;
            }
        }
        vol.label = label;
        Some(vol)
    }

    pub fn fat_bits(&self) -> u8 {
        self.bits
    }
    pub fn label(&self) -> &str {
        &self.label
    }
    pub fn cluster_bytes(&self) -> u32 {
        self.sec_per_clus * SECTOR_SIZE as u32
    }
    pub fn cluster_count(&self) -> u32 {
        self.clusters
    }
    pub fn total_bytes(&self) -> u64 {
        self.dev.sector_count() * SECTOR_SIZE as u64
    }
    pub fn device_name(&self) -> &str {
        self.dev.name()
    }

    fn cluster_lba(&self, c: u32) -> u64 {
        self.data_start + (c as u64 - 2) * self.sec_per_clus as u64
    }

    fn fat_byte(&self, off: u64) -> Result<u8, &'static str> {
        let sec = self.fat_start + off / SECTOR_SIZE as u64;
        if sec >= self.fat_start + self.fat_sectors {
            return Err("FAT offset out of range");
        }
        let mut c = self.fat_cache.lock();
        if c.0 != sec {
            self.dev.read_sectors(sec, 1, &mut c.1).map_err(|e| e.as_str())?;
            c.0 = sec;
        }
        Ok(c.1[(off % SECTOR_SIZE as u64) as usize])
    }

    /// Next cluster in the chain, or None at end-of-chain / bad cluster.
    fn next_cluster(&self, c: u32) -> Result<Option<u32>, &'static str> {
        let v = match self.bits {
            12 => {
                let off = c as u64 + c as u64 / 2;
                let w = self.fat_byte(off)? as u16 | ((self.fat_byte(off + 1)? as u16) << 8);
                let v = if c & 1 == 1 { w >> 4 } else { w & 0x0FFF } as u32;
                if v >= 0xFF7 { return Ok(None); }
                v
            }
            16 => {
                let off = c as u64 * 2;
                let v = self.fat_byte(off)? as u32 | ((self.fat_byte(off + 1)? as u32) << 8);
                if v >= 0xFFF7 { return Ok(None); }
                v
            }
            _ => {
                let off = c as u64 * 4;
                let mut v = 0u32;
                for i in 0..4 {
                    v |= (self.fat_byte(off + i)? as u32) << (8 * i);
                }
                let v = v & 0x0FFF_FFFF;
                if v >= 0x0FFF_FFF7 { return Ok(None); }
                v
            }
        };
        if v < 2 || v >= self.clusters + 2 {
            return Err("corrupt cluster chain");
        }
        Ok(Some(v))
    }

    /// The cluster chain starting at `first` (bounded by the cluster count).
    fn chain(&self, first: u32) -> Result<Vec<u32>, &'static str> {
        let mut out = Vec::new();
        if first < 2 || first >= self.clusters + 2 {
            return Err("bad start cluster");
        }
        let mut c = first;
        loop {
            out.push(c);
            if out.len() > self.clusters as usize {
                return Err("cluster chain loops");
            }
            match self.next_cluster(c)? {
                Some(n) => c = n,
                None => return Ok(out),
            }
        }
    }

    /// Raw bytes of a directory.
    fn dir_bytes(&self, loc: DirLoc) -> Result<Vec<u8>, &'static str> {
        match loc {
            DirLoc::FixedRoot => {
                let mut buf = vec![0u8; self.root_sectors as usize * SECTOR_SIZE];
                self.dev.read_sectors(self.root_start, self.root_sectors as usize, &mut buf).map_err(|e| e.as_str())?;
                Ok(buf)
            }
            DirLoc::Cluster(c) => {
                let chain = self.chain(c)?;
                let cb = self.cluster_bytes() as usize;
                if chain.len() * cb / 32 > MAX_DIR_ENTRIES {
                    return Err("directory too large");
                }
                let mut buf = vec![0u8; chain.len() * cb];
                self.read_runs(&chain, &mut buf)?;
                Ok(buf)
            }
        }
    }

    /// Read whole clusters `chain` into `out` (len = chain.len() * cluster
    /// bytes), coalescing physically consecutive clusters.
    fn read_runs(&self, chain: &[u32], out: &mut [u8]) -> Result<(), &'static str> {
        let cb = self.cluster_bytes() as usize;
        let spc = self.sec_per_clus as usize;
        let max_run = (128 / spc).max(1); // ≤ 64 KiB per device request
        let mut i = 0;
        while i < chain.len() {
            let mut n = 1;
            while i + n < chain.len() && n < max_run && chain[i + n] == chain[i] + n as u32 {
                n += 1;
            }
            self.dev
                .read_sectors(self.cluster_lba(chain[i]), n * spc, &mut out[i * cb..(i + n) * cb])
                .map_err(|e| e.as_str())?;
            i += n;
        }
        Ok(())
    }

    fn root_loc(&self) -> DirLoc {
        if self.bits == 32 { DirLoc::Cluster(self.root_cluster) } else { DirLoc::FixedRoot }
    }

    fn find_volume_label(&self) -> Result<String, &'static str> {
        let raw = self.dir_bytes(self.root_loc())?;
        for e in raw.chunks_exact(32) {
            if e[0] == 0 {
                break;
            }
            if e[0] != 0xE5 && e[11] & 0x3F != ATTR_LFN && e[11] & ATTR_VOLUME != 0 {
                return Ok(trim_label(&e[0..11]));
            }
        }
        Ok(String::new())
    }

    fn parse_dir(&self, raw: &[u8]) -> Vec<FatEntry> {
        let mut out = Vec::new();
        let mut lfn: Vec<u16> = Vec::new();
        let mut lfn_sum: u8 = 0;
        let mut lfn_next: u8 = 0; // next expected ordinal (counting down), 0 = none
        for e in raw.chunks_exact(32) {
            if e[0] == 0x00 {
                break;
            }
            if e[0] == 0xE5 {
                lfn_next = 0;
                lfn.clear();
                continue;
            }
            let attr = e[11];
            if attr & 0x3F == ATTR_LFN {
                let ord = e[0] & 0x1F;
                if e[0] & 0x40 != 0 {
                    lfn = vec![0xFFFF; ord as usize * 13];
                    lfn_sum = e[13];
                    lfn_next = ord;
                }
                if ord == 0 || ord != lfn_next || e[13] != lfn_sum {
                    lfn_next = 0;
                    lfn.clear();
                    continue;
                }
                let base = (ord as usize - 1) * 13;
                let mut k = 0;
                for &(o, n) in &[(1usize, 5usize), (14, 6), (28, 2)] {
                    for j in 0..n {
                        if base + k < lfn.len() {
                            lfn[base + k] = le16(e, o + j * 2);
                        }
                        k += 1;
                    }
                }
                lfn_next = ord - 1;
                continue;
            }
            let had_lfn = lfn_next == 0 && !lfn.is_empty() && lfn_sum == lfn_checksum(e);
            let long = if had_lfn {
                let units: Vec<u16> = lfn.iter().copied().take_while(|&u| u != 0 && u != 0xFFFF).collect();
                Some(char::decode_utf16(units).map(|r| r.unwrap_or('\u{FFFD}')).collect::<String>())
            } else {
                None
            };
            lfn.clear();
            lfn_next = 0;
            if attr & ATTR_VOLUME != 0 {
                continue;
            }
            let short = short_name(e);
            if short == "." || short == ".." {
                continue;
            }
            let hi = if self.bits == 32 { (le16(e, 20) as u32) << 16 } else { 0 };
            out.push(FatEntry {
                name: long.filter(|s| !s.is_empty()).unwrap_or_else(|| short.clone()),
                short_name: short,
                is_dir: attr & ATTR_DIR != 0,
                size: le32(e, 28),
                first_cluster: hi | le16(e, 26) as u32,
                attr,
                mtime: dos_to_unix(le16(e, 24), le16(e, 22)),
            });
        }
        out
    }

    /// Entries of the root directory.
    pub fn read_root(&self) -> Result<Vec<FatEntry>, &'static str> {
        Ok(self.parse_dir(&self.dir_bytes(self.root_loc())?))
    }

    /// Entries of a subdirectory entry.
    pub fn read_dir(&self, dir: &FatEntry) -> Result<Vec<FatEntry>, &'static str> {
        if !dir.is_dir {
            return Err("not a directory");
        }
        if dir.first_cluster == 0 {
            return self.read_root(); // ".." of a first-level dir points at root
        }
        Ok(self.parse_dir(&self.dir_bytes(DirLoc::Cluster(dir.first_cluster))?))
    }

    /// Resolve a `/`-separated path (case-insensitive, long or short names).
    pub fn lookup(&self, path: &str) -> Result<Option<FatEntry>, &'static str> {
        let mut cur: Option<FatEntry> = None; // None = root
        for comp in path.split('/').filter(|c| !c.is_empty()) {
            let entries = match &cur {
                None => self.read_root()?,
                Some(e) => self.read_dir(e)?,
            };
            let found = entries
                .into_iter()
                .find(|e| e.name.eq_ignore_ascii_case(comp) || e.short_name.eq_ignore_ascii_case(comp))
                .ok_or("no such file or directory")?;
            cur = Some(found);
        }
        Ok(cur)
    }

    pub fn read_dir_path(&self, path: &str) -> Result<Vec<FatEntry>, &'static str> {
        match self.lookup(path)? {
            None => self.read_root(),
            Some(e) => self.read_dir(&e),
        }
    }

    /// Whole file contents (`max` bytes at most).
    pub fn read_file(&self, f: &FatEntry, max: usize) -> Result<Vec<u8>, &'static str> {
        if f.is_dir {
            return Err("is a directory");
        }
        let size = f.size as usize;
        if size > max {
            return Err("file too large");
        }
        if size == 0 {
            return Ok(Vec::new());
        }
        let cb = self.cluster_bytes() as usize;
        let need = (size + cb - 1) / cb;
        let chain = self.chain(f.first_cluster)?;
        if chain.len() < need {
            return Err("cluster chain shorter than file size");
        }
        let mut buf = vec![0u8; need * cb];
        self.read_runs(&chain[..need], &mut buf)?;
        buf.truncate(size);
        Ok(buf)
    }
}

// ── Usage ───────────────────────────────────────────────────────────────────

impl FatVolume {
    /// Number of free clusters, counted by walking the FAT (batched reads).
    /// None if the FAT is larger than `max_fat_sectors` (too slow to scan in
    /// one syscall) or unreadable.
    pub fn free_clusters(&self, max_fat_sectors: u64) -> Option<u32> {
        if self.fat_sectors > max_fat_sectors {
            return None;
        }
        const BATCH: u64 = 64;
        let mut free = 0u32;
        let mut buf = vec![0u8; BATCH as usize * SECTOR_SIZE];
        let last = self.clusters as u64 + 2; // entries 2..last are clusters
        let bytes_needed = match self.bits {
            12 => (last * 3 + 1) / 2,
            16 => last * 2,
            _ => last * 4,
        };
        let secs = ((bytes_needed + SECTOR_SIZE as u64 - 1) / SECTOR_SIZE as u64).min(self.fat_sectors);
        if self.bits == 12 {
            // Small by definition (< 4085 clusters): read it whole.
            let mut fat = vec![0u8; secs as usize * SECTOR_SIZE];
            self.dev.read_sectors(self.fat_start, secs as usize, &mut fat).ok()?;
            for c in 2..last {
                let off = (c + c / 2) as usize;
                if off + 1 >= fat.len() {
                    break;
                }
                let w = fat[off] as u16 | ((fat[off + 1] as u16) << 8);
                let v = if c & 1 == 1 { w >> 4 } else { w & 0x0FFF };
                if v == 0 {
                    free += 1;
                }
            }
            return Some(free);
        }
        let esize: u64 = if self.bits == 16 { 2 } else { 4 };
        let mut s = 0u64;
        while s < secs {
            let n = (secs - s).min(BATCH);
            let chunk = &mut buf[..n as usize * SECTOR_SIZE];
            self.dev.read_sectors(self.fat_start + s, n as usize, chunk).ok()?;
            let first_entry = s * SECTOR_SIZE as u64 / esize;
            for (i, e) in chunk.chunks_exact(esize as usize).enumerate() {
                let idx = first_entry + i as u64;
                if idx < 2 || idx >= last {
                    continue;
                }
                let v = if esize == 2 { le16(e, 0) as u32 } else { le32(e, 0) & 0x0FFF_FFFF };
                if v == 0 {
                    free += 1;
                }
            }
            s += n;
        }
        Some(free)
    }
}

// ── Formatting (mkfs.fat) ───────────────────────────────────────────────────
//
// A fresh, empty FAT16 / FAT32 volume laid out as the Microsoft FAT spec
// ("fatgen103") prescribes, so the reader above (and any other OS) accepts
// it. Formatting is split into a *plan* (pure arithmetic + the handful of
// metadata sectors) and the sector ranges that must be zeroed, so a caller
// can do the slow zeroing incrementally. The boot sector is written LAST:
// an interrupted format never leaves a volume that looks valid.

/// Geometry of a planned FAT volume.
#[derive(Debug, Clone, Copy)]
pub struct FatLayout {
    pub bits: u8,
    pub spc: u32,
    pub reserved: u32,
    pub nfats: u32,
    pub fat_sectors: u32,
    pub root_entries: u32,
    pub root_sectors: u32,
    pub total: u32,
    pub clusters: u32,
}

impl FatLayout {
    pub fn data_start(&self) -> u64 {
        self.reserved as u64 + self.nfats as u64 * self.fat_sectors as u64 + self.root_sectors as u64
    }
}

fn layout_for(total: u32, bits: u8, spc: u32) -> FatLayout {
    let (reserved, root_entries) = if bits == 32 { (32u32, 0u32) } else { (1u32, 512u32) };
    let nfats = 2u32;
    let root_sectors = (root_entries * 32 + SECTOR_SIZE as u32 - 1) / SECTOR_SIZE as u32;
    // fatgen103: FATSz = ceil((DskSize - (Rsvd + RootSecs)) / ((256*SPC + NumFATs) [/2 for FAT32]))
    let tmp1 = total as u64 - (reserved + root_sectors) as u64;
    let mut tmp2 = 256 * spc as u64 + nfats as u64;
    if bits == 32 {
        tmp2 /= 2;
    }
    let fat_sectors = ((tmp1 + tmp2 - 1) / tmp2) as u32;
    let meta = reserved as u64 + nfats as u64 * fat_sectors as u64 + root_sectors as u64;
    let clusters = if total as u64 > meta { ((total as u64 - meta) / spc as u64) as u32 } else { 0 };
    FatLayout { bits, spc, reserved, nfats, fat_sectors, root_entries, root_sectors, total, clusters }
}

/// Valid cluster count for the FAT type (the reader decides by count).
fn layout_ok(l: &FatLayout) -> bool {
    let entries_per_fat = l.fat_sectors as u64 * SECTOR_SIZE as u64 * 8 / l.bits as u64;
    let range = match l.bits {
        16 => (4085..65525).contains(&l.clusters),
        _ => l.clusters >= 65525 && l.clusters < 0x0FFF_FFF5,
    };
    range && entries_per_fat >= l.clusters as u64 + 2
}

/// Plan a FAT volume of `total` sectors. `want_bits` 16 / 32, or 0 = choose
/// by size (FAT32 from 64 MiB up). Err if the size does not fit the type.
pub fn plan_layout(total_sectors: u64, want_bits: u8) -> Result<FatLayout, &'static str> {
    if total_sectors > u32::MAX as u64 {
        return Err("volume too large for FAT (over 2 TiB)");
    }
    let total = total_sectors as u32;
    let mib = total_sectors / 2048;
    let bits = match want_bits {
        0 => if mib >= 64 { 32 } else { 16 },
        16 | 32 => want_bits,
        _ => return Err("unsupported FAT type"),
    };
    // Starting cluster size (Microsoft's defaults), then nudged until the
    // cluster count lands in the type's range.
    let mut spc: u32 = if bits == 32 {
        if mib <= 260 { 1 } else if mib <= 8 * 1024 { 8 } else if mib <= 16 * 1024 { 16 } else if mib <= 32 * 1024 { 32 } else { 64 }
    } else if mib <= 16 { 2 } else if mib <= 128 { 4 } else if mib <= 256 { 8 } else if mib <= 512 { 16 } else if mib <= 1024 { 32 } else { 64 };
    for _ in 0..16 {
        if total < 64 {
            break;
        }
        let l = layout_for(total, bits, spc);
        if layout_ok(&l) {
            return Ok(l);
        }
        let too_few = if bits == 16 { l.clusters < 4085 } else { l.clusters < 65525 };
        if too_few {
            if spc == 1 {
                break;
            }
            spc /= 2;
        } else {
            // FAT16 stops at 32 KiB clusters (2 GiB), the portable limit.
            if spc >= if bits == 16 { 64 } else { 128 } {
                break;
            }
            spc *= 2;
        }
    }
    Err(if bits == 16 { "size does not fit FAT16 (8 MiB - 2 GiB)" } else { "size does not fit FAT32 (at least 33 MiB)" })
}

/// Sanitise a volume label: 1-11 of `A-Z 0-9 _ -` and space (lowercase is
/// upper-cased). Empty = "NO NAME". None if it has other characters.
pub fn clean_label(label: &str) -> Option<[u8; 11]> {
    let t = label.trim();
    if t.len() > 11 {
        return None;
    }
    let mut out = [b' '; 11];
    for (i, c) in t.bytes().enumerate() {
        let u = c.to_ascii_uppercase();
        if !(u.is_ascii_uppercase() || u.is_ascii_digit() || u == b'_' || u == b'-' || u == b' ') {
            return None;
        }
        out[i] = u;
    }
    if t.is_empty() {
        out.copy_from_slice(b"NO NAME    ");
    }
    Some(out)
}

/// What a format must write: `zero` ranges (lba, count) first, then the
/// `meta` sectors in order (boot sector last).
pub struct FormatPlan {
    pub layout: FatLayout,
    pub zero: Vec<(u64, u64)>,
    pub meta: Vec<(u64, [u8; SECTOR_SIZE])>,
}

fn put16(b: &mut [u8], o: usize, v: u16) {
    b[o..o + 2].copy_from_slice(&v.to_le_bytes());
}
fn put32(b: &mut [u8], o: usize, v: u32) {
    b[o..o + 4].copy_from_slice(&v.to_le_bytes());
}

/// Build the format plan for a device of `total_sectors` (starting at
/// `hidden` on its disk, informational). `label` from `clean_label`.
pub fn format_plan(total_sectors: u64, want_bits: u8, label: &[u8; 11], serial: u32, hidden: u32) -> Result<FormatPlan, &'static str> {
    let l = plan_layout(total_sectors, want_bits)?;
    let has_label = label != b"NO NAME    ";
    let mut bs = [0u8; SECTOR_SIZE];
    bs[0] = 0xEB;
    bs[1] = if l.bits == 32 { 0x58 } else { 0x3C };
    bs[2] = 0x90;
    bs[3..11].copy_from_slice(b"MIKROOS ");
    put16(&mut bs, 11, SECTOR_SIZE as u16);
    bs[13] = l.spc as u8;
    put16(&mut bs, 14, l.reserved as u16);
    bs[16] = l.nfats as u8;
    put16(&mut bs, 17, l.root_entries as u16);
    if l.bits == 16 && l.total < 65536 {
        put16(&mut bs, 19, l.total as u16);
    } else {
        put32(&mut bs, 32, l.total);
    }
    bs[21] = 0xF8;
    put16(&mut bs, 24, 63);
    put16(&mut bs, 26, 255);
    put32(&mut bs, 28, hidden);
    let ext = if l.bits == 32 {
        put32(&mut bs, 36, l.fat_sectors);
        put32(&mut bs, 44, 2); // root cluster
        put16(&mut bs, 48, 1); // FSInfo
        put16(&mut bs, 50, 6); // backup boot sector
        64
    } else {
        put16(&mut bs, 22, l.fat_sectors as u16);
        36
    };
    bs[ext] = 0x80; // drive number
    bs[ext + 2] = 0x29; // extended boot signature
    put32(&mut bs, ext + 3, serial);
    bs[ext + 7..ext + 18].copy_from_slice(label);
    bs[ext + 18..ext + 26].copy_from_slice(if l.bits == 32 { b"FAT32   " } else { b"FAT16   " });
    // Not bootable: `int 0x18` (boot failed → next device) at the jump target.
    let code = ext + 26;
    bs[code] = 0xCD;
    bs[code + 1] = 0x18;
    bs[510] = 0x55;
    bs[511] = 0xAA;

    let data_start = l.data_start();
    let mut zero = Vec::new();
    zero.push((0u64, l.reserved as u64));
    zero.push((l.reserved as u64, l.nfats as u64 * l.fat_sectors as u64));
    if l.bits == 32 {
        zero.push((data_start, l.spc as u64)); // root directory cluster 2
    } else {
        zero.push((l.reserved as u64 + l.nfats as u64 * l.fat_sectors as u64, l.root_sectors as u64));
    }
    if total_sectors > data_start + l.spc as u64 + 1 {
        zero.push((total_sectors - 1, 1)); // a stale backup GPT header
    }

    let mut meta: Vec<(u64, [u8; SECTOR_SIZE])> = Vec::new();
    // First FAT sector of each copy: media + reserved entries (+ root EOC).
    let mut fat0 = [0u8; SECTOR_SIZE];
    if l.bits == 32 {
        put32(&mut fat0, 0, 0x0FFF_FFF8);
        put32(&mut fat0, 4, 0x0FFF_FFFF);
        put32(&mut fat0, 8, 0x0FFF_FFFF);
    } else {
        put16(&mut fat0, 0, 0xFFF8);
        put16(&mut fat0, 2, 0xFFFF);
    }
    for k in 0..l.nfats as u64 {
        meta.push((l.reserved as u64 + k * l.fat_sectors as u64, fat0));
    }
    if has_label {
        let mut root = [0u8; SECTOR_SIZE];
        root[0..11].copy_from_slice(label);
        root[11] = ATTR_VOLUME;
        let root_lba = if l.bits == 32 { data_start } else { l.reserved as u64 + l.nfats as u64 * l.fat_sectors as u64 };
        meta.push((root_lba, root));
    }
    if l.bits == 32 {
        let mut fsi = [0u8; SECTOR_SIZE];
        put32(&mut fsi, 0, 0x4161_5252);
        put32(&mut fsi, 484, 0x6141_7272);
        put32(&mut fsi, 488, l.clusters - 1); // all free but the root cluster
        put32(&mut fsi, 492, 3);
        fsi[510] = 0x55;
        fsi[511] = 0xAA;
        meta.push((1, fsi));
        meta.push((7, fsi));
        meta.push((6, bs)); // backup boot sector
    }
    meta.push((0, bs)); // commit point: written last
    Ok(FormatPlan { layout: l, zero, meta })
}
