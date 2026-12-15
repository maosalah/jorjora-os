//! MikroFS - Simple Persistent Filesystem for MikroOS
//! 
//! A simple filesystem format that persists to disk (512-byte sectors):
//! - Sector 99: quota table
//! - Sector 100: superblock (magic, version, file count, table size, CRC32)
//! - Sectors 101..133: file table, slots 0..64 (two 256-byte entries/sector)
//! - Sectors 512..1025: write-ahead journal (`journal.rs`)
//! - v2 only: sectors 1025..1249: extension file table, slots 64..512
//! - everything else (minus fsd's partition): file data extents
//!
//! Format versions: v1 (the original) has the 64-slot table only and still
//! mounts unchanged; v2 (new disks) adds the extension table for 512 entries.
//!
//! All disk I/O goes through the block layer's system disk
//! (`drivers::blockdev::sys_*`), which addresses any LBA the device has
//! (the ATA adapter switches to LBA48 above the LBA28 limit).

use alloc::string::String;
use alloc::vec::Vec;
use spin::Mutex;
use lazy_static::lazy_static;
use crate::drivers::blockdev::{self, SECTOR_SIZE};

/// Read one sector of the system disk.
fn rd(lba: u64, buf: &mut [u8; SECTOR_SIZE]) -> Result<(), &'static str> {
    blockdev::sys_read_sector(lba, buf)
}

/// Write one sector of the system disk directly (not journaled).
fn wr(lba: u64, buf: &[u8; SECTOR_SIZE]) -> Result<(), &'static str> {
    blockdev::sys_write_sector(lba, buf)
}

/// File attributes that can be persisted
#[derive(Debug, Clone, Default)]
pub struct FileAttributes {
    pub hidden: bool,
    pub locked: bool,
    pub read: bool,
    pub write: bool,
    pub execute: bool,
    pub tags: Vec<String>,
    /// Full POSIX ownership. `None` on legacy entries written before it was
    /// persisted (only the coarse r/w/x booleans above exist for those).
    pub owner: Option<FileOwner>,
}

/// Mode bits + owning uid/gid, persisted per entry (see `ATTR_OWNER`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FileOwner {
    pub mode: u16,
    pub uid: u32,
    pub gid: u32,
}

/// Public persistent directory entry metadata.
#[derive(Debug, Clone)]
pub struct MikroFsEntry {
    pub name: String,
    pub size: u64,
    pub attrs: FileAttributes,
    pub is_dir: bool,
    pub is_symlink: bool,
    pub is_hardlink: bool,
}

/// Filesystem magic number
const MIKROFS_MAGIC: u32 = 0x4D494B52; // "MIKR"
/// Original format: 64-entry table only.
const MIKROFS_V1: u32 = 1;
/// Extended table (512 entries) for new disks.
const MIKROFS_V2: u32 = 2;

/// Filesystem layout
const QUOTA_SECTOR: u64 = 99;            // Reserved metadata sector (quota table)
const SUPERBLOCK_SECTOR: u64 = 100;      // Start at sector 100 to avoid boot area
const FILE_TABLE_START: u64 = 101;
const FILE_TABLE_SECTORS: u64 = 32;      // 32 sectors = 64 file entries
const DATA_START: u64 = 133;
/// First sector after the write-ahead journal (header + log ring).
const JOURNAL_END: u64 = super::journal::JOURNAL_START + 1 + super::journal::JOURNAL_LOG_SECTORS;

/// Maximum file entry size in bytes (256 bytes per entry)
const FILE_ENTRY_SIZE: usize = 256;
const ENTRIES_PER_SECTOR: usize = SECTOR_SIZE / FILE_ENTRY_SIZE;
const MAX_FILENAME_LEN: usize = 128;
/// Slots in the primary table (all a v1 disk has).
const MAX_FILES_V1: usize = (FILE_TABLE_SECTORS as usize * SECTOR_SIZE) / FILE_ENTRY_SIZE;
/// v2 extension table: right after the journal, 224 sectors = 448 more slots.
const EXT_TABLE_START: u64 = JOURNAL_END;
const EXT_TABLE_SECTORS: u64 = 224;
const EXT_TABLE_END: u64 = EXT_TABLE_START + EXT_TABLE_SECTORS;
const MAX_FILES_V2: usize = MAX_FILES_V1 + EXT_TABLE_SECTORS as usize * ENTRIES_PER_SECTOR;
/// Smallest disk formatted as v2 (table + some data space after it).
const V2_MIN_SECTORS: u64 = EXT_TABLE_END + 1024;

/// File entry flags
const FILE_FLAG_USED: u8 = 0x01;
const FILE_FLAG_DIRECTORY: u8 = 0x02;
/// Data sectors are stored XTS-AES encrypted (tweak = absolute sector).
const FILE_FLAG_ENCRYPTED: u8 = 0x04;
/// With FILE_FLAG_ENCRYPTED: cipher version 2 (AES-256-XTS). Absent = legacy
/// version 1 (AES-128-XTS). Every write re-encrypts with the current version
/// (see `encrypt::CipherVersion`), so v1 files upgrade on their next write.
const FILE_FLAG_XTS_V2: u8 = 0x20;
/// Entry is a symbolic link; its data holds the (UTF-8) target path.
const FILE_FLAG_SYMLINK: u8 = 0x08;
/// Entry is a hardlink; its data holds the (UTF-8) canonical path it shares
/// storage with (mirrors the symlink representation, but resolved transparently).
const FILE_FLAG_HARDLINK: u8 = 0x10;

/// Attribute flags (stored in attr_flags byte)
const ATTR_HIDDEN: u8 = 0x01;
const ATTR_LOCKED: u8 = 0x02;
/// The entry carries a `FileOwner` (mode, uid, gid) in the LAST tag slot, so
/// such entries hold at most `MAX_TAGS - 1` tags. Entries without this flag are
/// legacy and decode exactly as before (4 tags, no ownership).
const ATTR_OWNER: u8 = 0x04;
/// Byte offset of the `FileOwner` record inside the `tags` array.
const OWNER_OFF: usize = (MAX_TAGS - 1) * MAX_TAG_LEN;

/// Permission bits
const PERM_READ: u8 = 0x01;
const PERM_WRITE: u8 = 0x02;
const PERM_EXEC: u8 = 0x04;

/// Tag storage constants. Tag stride is 21 (not 24) so the three 4-byte POSIX
/// timestamps fit before the entry CRC: tags occupy 153..237, atime 237..241,
/// ctime 241..245, mtime 245..249, (gap 249..252), CRC 252..256. `mtime` keeps
/// offset 245 from the previous format so existing entries still read it.
const MAX_TAGS: usize = 4;
const MAX_TAG_LEN: usize = 21;
/// On-disk offsets of the 4-byte timestamps (Unix seconds; 0 = unknown/legacy).
const ENTRY_ATIME_OFF: usize = 237;
const ENTRY_CTIME_OFF: usize = 241;
const ENTRY_MTIME_OFF: usize = 245;

/// On-disk offset of the per-entry CRC32 (last 4 bytes of a 256-byte entry).
const ENTRY_CRC_OFF: usize = FILE_ENTRY_SIZE - 4; // 252
/// On-disk offset of the superblock CRC32 (last 4 bytes of its sector).
const SB_CRC_OFF: usize = SECTOR_SIZE - 4; // 508

/// IEEE 802.3 CRC32 (bitwise, no table — fine for sector-sized buffers).
pub(crate) fn crc32(data: &[u8]) -> u32 {
    let mut crc: u32 = 0xFFFF_FFFF;
    for &b in data {
        crc ^= b as u32;
        for _ in 0..8 {
            let mask = (crc & 1).wrapping_neg();
            crc = (crc >> 1) ^ (0xEDB8_8320 & mask);
        }
    }
    !crc
}

/// File entry structure (256 bytes)
#[repr(C)]
#[derive(Clone)]
pub struct FileEntry {
    pub flags: u8,                        // 1 byte (offset 0)
    pub name_len: u8,                     // 1 byte (offset 1)
    pub name: [u8; MAX_FILENAME_LEN],     // 128 bytes (offset 2-129)
    pub size: u64,                        // 8 bytes (offset 130-137)
    pub data_sector: u64,                 // 8 bytes (offset 138-145)
    pub data_sectors: u32,                // 4 bytes (offset 146-149)
    // Attribute storage (offset 150+)
    pub attr_flags: u8,                   // 1 byte: bit 0=hidden, bit 1=locked
    pub permissions: u8,                  // 1 byte: bit 0=read, bit 1=write, bit 2=exec
    pub tag_count: u8,                    // 1 byte: number of tags (max 4)
    pub tags: [u8; MAX_TAGS * MAX_TAG_LEN], // 84 bytes: 4 tags x 21 chars
    /// Access time (Unix seconds; 0 = unknown/legacy). relatime-updated.
    pub atime: u32,
    /// Status-change time (Unix seconds): metadata or content change.
    pub ctime: u32,
    /// Modification time (Unix seconds; 0 = unknown/legacy): content change.
    pub mtime: u32,
    pub _reserved: [u8; 3],               // padding (offset 249..252)
    /// In-memory only (not serialized): set on load if the stored CRC32 did not
    /// match the entry bytes. A corrupt used entry is dropped at load time.
    pub corrupt: bool,
}

impl FileEntry {
    pub fn new() -> Self {
        FileEntry {
            flags: 0,
            name_len: 0,
            name: [0; MAX_FILENAME_LEN],
            size: 0,
            data_sector: 0,
            data_sectors: 0,
            attr_flags: 0,
            permissions: PERM_READ | PERM_WRITE, // Default: read+write
            tag_count: 0,
            tags: [0; MAX_TAGS * MAX_TAG_LEN],
            atime: 0,
            ctime: 0,
            mtime: 0,
            _reserved: [0; 3],
            corrupt: false,
        }
    }

    pub fn is_used(&self) -> bool {
        self.flags & FILE_FLAG_USED != 0
    }

    pub fn is_encrypted(&self) -> bool {
        self.flags & FILE_FLAG_ENCRYPTED != 0
    }

    /// Cipher version of an encrypted entry's data sectors.
    pub fn cipher_version(&self) -> super::encrypt::CipherVersion {
        if self.flags & FILE_FLAG_XTS_V2 != 0 {
            super::encrypt::CipherVersion::V2Aes256Xts
        } else {
            super::encrypt::CipherVersion::V1Aes128Xts
        }
    }

    pub fn is_symlink(&self) -> bool {
        self.flags & FILE_FLAG_SYMLINK != 0
    }

    pub fn is_hardlink(&self) -> bool {
        self.flags & FILE_FLAG_HARDLINK != 0
    }

    pub fn is_dir(&self) -> bool {
        self.flags & FILE_FLAG_DIRECTORY != 0
    }

    pub fn get_name(&self) -> String {
        let len = self.name_len as usize;
        if len > MAX_FILENAME_LEN {
            return String::new();
        }
        String::from_utf8_lossy(&self.name[..len]).into_owned()
    }

    pub fn set_name(&mut self, name: &str) {
        let bytes = name.as_bytes();
        let len = core::cmp::min(bytes.len(), MAX_FILENAME_LEN);
        self.name[..len].copy_from_slice(&bytes[..len]);
        self.name_len = len as u8;
    }

    fn to_bytes(&self) -> [u8; FILE_ENTRY_SIZE] {
        let mut bytes = [0u8; FILE_ENTRY_SIZE];
        bytes[0] = self.flags;
        bytes[1] = self.name_len;
        bytes[2..130].copy_from_slice(&self.name);
        bytes[130..138].copy_from_slice(&self.size.to_le_bytes());
        bytes[138..146].copy_from_slice(&self.data_sector.to_le_bytes());
        bytes[146..150].copy_from_slice(&self.data_sectors.to_le_bytes());
        // Store attributes
        bytes[150] = self.attr_flags;
        bytes[151] = self.permissions;
        bytes[152] = self.tag_count;
        bytes[153..153 + MAX_TAGS * MAX_TAG_LEN].copy_from_slice(&self.tags);
        bytes[ENTRY_ATIME_OFF..ENTRY_ATIME_OFF + 4].copy_from_slice(&self.atime.to_le_bytes());
        bytes[ENTRY_CTIME_OFF..ENTRY_CTIME_OFF + 4].copy_from_slice(&self.ctime.to_le_bytes());
        bytes[ENTRY_MTIME_OFF..ENTRY_MTIME_OFF + 4].copy_from_slice(&self.mtime.to_le_bytes());
        // Integrity: CRC32 over the entry body (everything before the CRC field).
        let crc = crc32(&bytes[..ENTRY_CRC_OFF]);
        bytes[ENTRY_CRC_OFF..FILE_ENTRY_SIZE].copy_from_slice(&crc.to_le_bytes());
        bytes
    }

    fn from_bytes(bytes: &[u8]) -> Self {
        let mut entry = FileEntry::new();
        if bytes.len() >= FILE_ENTRY_SIZE {
            entry.flags = bytes[0];
            entry.name_len = bytes[1];
            entry.name.copy_from_slice(&bytes[2..130]);
            entry.size = u64::from_le_bytes(bytes[130..138].try_into().unwrap_or([0; 8]));
            entry.data_sector = u64::from_le_bytes(bytes[138..146].try_into().unwrap_or([0; 8]));
            entry.data_sectors = u32::from_le_bytes(bytes[146..150].try_into().unwrap_or([0; 4]));
            // Load attributes
            entry.attr_flags = bytes[150];
            entry.permissions = bytes[151];
            entry.tag_count = bytes[152];
            entry.tags.copy_from_slice(&bytes[153..153 + MAX_TAGS * MAX_TAG_LEN]);
            entry.atime = u32::from_le_bytes(
                bytes[ENTRY_ATIME_OFF..ENTRY_ATIME_OFF + 4].try_into().unwrap_or([0; 4]),
            );
            entry.ctime = u32::from_le_bytes(
                bytes[ENTRY_CTIME_OFF..ENTRY_CTIME_OFF + 4].try_into().unwrap_or([0; 4]),
            );
            entry.mtime = u32::from_le_bytes(
                bytes[ENTRY_MTIME_OFF..ENTRY_MTIME_OFF + 4].try_into().unwrap_or([0; 4]),
            );
            // Verify CRC32. A stored 0 means "legacy / no checksum" (entries
            // written before checksums existed) and is accepted; a non-zero
            // mismatch flags corruption.
            let stored = u32::from_le_bytes(
                bytes[ENTRY_CRC_OFF..FILE_ENTRY_SIZE].try_into().unwrap_or([0; 4]),
            );
            if stored != 0 && stored != crc32(&bytes[..ENTRY_CRC_OFF]) {
                entry.corrupt = true;
            }
        }
        entry
    }

    /// Get file attributes
    pub fn get_attributes(&self) -> FileAttributes {
        let mut attrs = FileAttributes {
            hidden: self.attr_flags & ATTR_HIDDEN != 0,
            locked: self.attr_flags & ATTR_LOCKED != 0,
            read: self.permissions & PERM_READ != 0,
            write: self.permissions & PERM_WRITE != 0,
            execute: self.permissions & PERM_EXEC != 0,
            tags: Vec::new(),
            owner: None,
        };
        let has_owner = self.attr_flags & ATTR_OWNER != 0;
        let max_tags = if has_owner { MAX_TAGS - 1 } else { MAX_TAGS };
        if has_owner {
            let o = &self.tags[OWNER_OFF..OWNER_OFF + 10];
            attrs.owner = Some(FileOwner {
                mode: u16::from_le_bytes([o[0], o[1]]) & 0o7777,
                uid: u32::from_le_bytes([o[2], o[3], o[4], o[5]]),
                gid: u32::from_le_bytes([o[6], o[7], o[8], o[9]]),
            });
        }

        // Parse tags
        for i in 0..self.tag_count as usize {
            if i >= max_tags {
                break;
            }
            let start = i * MAX_TAG_LEN;
            let tag_bytes = &self.tags[start..start + MAX_TAG_LEN];
            // Find null terminator or end
            let len = tag_bytes.iter().position(|&b| b == 0).unwrap_or(MAX_TAG_LEN);
            if len > 0 {
                let tag = String::from_utf8_lossy(&tag_bytes[..len]).into_owned();
                attrs.tags.push(tag);
            }
        }
        
        attrs
    }

    /// Set file attributes
    pub fn set_attributes(&mut self, attrs: &FileAttributes) {
        // Set attr_flags
        self.attr_flags = 0;
        if attrs.hidden { self.attr_flags |= ATTR_HIDDEN; }
        if attrs.locked { self.attr_flags |= ATTR_LOCKED; }
        
        // Set permissions
        self.permissions = 0;
        if attrs.read { self.permissions |= PERM_READ; }
        if attrs.write { self.permissions |= PERM_WRITE; }
        if attrs.execute { self.permissions |= PERM_EXEC; }
        
        // Set tags (one slot fewer when the ownership record takes the last one)
        self.tags = [0; MAX_TAGS * MAX_TAG_LEN];
        self.tag_count = 0;
        let max_tags = if attrs.owner.is_some() { MAX_TAGS - 1 } else { MAX_TAGS };
        if let Some(o) = attrs.owner {
            self.attr_flags |= ATTR_OWNER;
            let rec = &mut self.tags[OWNER_OFF..OWNER_OFF + 10];
            rec[0..2].copy_from_slice(&(o.mode & 0o7777).to_le_bytes());
            rec[2..6].copy_from_slice(&o.uid.to_le_bytes());
            rec[6..10].copy_from_slice(&o.gid.to_le_bytes());
        }
        for (i, tag) in attrs.tags.iter().enumerate() {
            if i >= max_tags {
                break;
            }
            let tag_bytes = tag.as_bytes();
            let len = core::cmp::min(tag_bytes.len(), MAX_TAG_LEN - 1);
            let start = i * MAX_TAG_LEN;
            self.tags[start..start + len].copy_from_slice(&tag_bytes[..len]);
            self.tag_count += 1;
        }
    }
}

/// Superblock structure
struct Superblock {
    magic: u32,
    version: u32,
    file_count: u32,
    next_data_sector: u64,
    /// Table slots (bytes 24..28; 0 on legacy v1 superblocks = 64).
    max_files: u32,
}

impl Superblock {
    fn to_bytes(&self) -> [u8; SECTOR_SIZE] {
        let mut bytes = [0u8; SECTOR_SIZE];
        bytes[0..4].copy_from_slice(&self.magic.to_le_bytes());
        bytes[4..8].copy_from_slice(&self.version.to_le_bytes());
        bytes[8..12].copy_from_slice(&self.file_count.to_le_bytes());
        bytes[16..24].copy_from_slice(&self.next_data_sector.to_le_bytes());
        bytes[24..28].copy_from_slice(&self.max_files.to_le_bytes());
        let crc = crc32(&bytes[..SB_CRC_OFF]);
        bytes[SB_CRC_OFF..SECTOR_SIZE].copy_from_slice(&crc.to_le_bytes());
        bytes
    }

    fn from_bytes(bytes: &[u8; SECTOR_SIZE]) -> Self {
        Superblock {
            magic: u32::from_le_bytes(bytes[0..4].try_into().unwrap_or([0; 4])),
            version: u32::from_le_bytes(bytes[4..8].try_into().unwrap_or([0; 4])),
            file_count: u32::from_le_bytes(bytes[8..12].try_into().unwrap_or([0; 4])),
            next_data_sector: u64::from_le_bytes(bytes[16..24].try_into().unwrap_or([0; 8])),
            max_files: u32::from_le_bytes(bytes[24..28].try_into().unwrap_or([0; 4])),
        }
    }

    /// True if the on-disk CRC matches (or is a legacy zero).
    fn crc_ok(bytes: &[u8; SECTOR_SIZE]) -> bool {
        let stored = u32::from_le_bytes(
            bytes[SB_CRC_OFF..SECTOR_SIZE].try_into().unwrap_or([0; 4]),
        );
        stored == 0 || stored == crc32(&bytes[..SB_CRC_OFF])
    }
}

/// Result of a filesystem integrity check.
#[derive(Default, Clone, Copy)]
pub struct FsckReport {
    pub used: u32,
    /// Entries that are unusable (bad CRC, bad name, bad or overlapping
    /// extent) — all counted here; the specific causes below.
    pub corrupt: u32,
    pub repaired: u32,
    pub bad_superblock: bool,
    pub bad_magic: bool,
    /// Extents outside the data regions (metadata, journal, fsd, past disk end).
    pub bad_extent: u32,
    /// Extents overlapping another entry's extent.
    pub overlaps: u32,
    /// Entries whose parent directory has no entry (informational: boot
    /// hydration recreates missing parents).
    pub orphans: u32,
}

impl FsckReport {
    pub fn clean(&self) -> bool {
        self.corrupt == 0 && !self.bad_superblock && !self.bad_magic
    }
}

/// Persistent filesystem manager
pub struct MikroFs {
    initialized: bool,
    file_table: Vec<FileEntry>,
    next_data_sector: u64,
    /// On-disk format version (`MIKROFS_V1` / `MIKROFS_V2`).
    version: u32,
    /// Table slots this volume has (64 on v1, 512 on v2).
    max_files: usize,
}

/// Disk location (sector, byte offset) of table slot `i`.
fn slot_location(i: usize) -> (u64, usize) {
    let (base, j) = if i < MAX_FILES_V1 { (FILE_TABLE_START, i) } else { (EXT_TABLE_START, i - MAX_FILES_V1) };
    (base + (j / ENTRIES_PER_SECTOR) as u64, (j % ENTRIES_PER_SECTOR) * FILE_ENTRY_SIZE)
}

impl MikroFs {
    pub fn new() -> Self {
        MikroFs {
            initialized: false,
            file_table: Vec::new(),
            next_data_sector: DATA_START,
            version: MIKROFS_V1,
            max_files: MAX_FILES_V1,
        }
    }

    /// Initialize filesystem - load from disk or format if needed
    pub fn init(&mut self) -> bool {
        if !blockdev::sys_present() {
            return false;
        }

        // Try to read superblock
        let mut sector = [0u8; SECTOR_SIZE];
        if rd(SUPERBLOCK_SECTOR, &mut sector).is_err() {
            return false;
        }

        let sb = Superblock::from_bytes(&sector);

        if sb.magic != MIKROFS_MAGIC {
            // Filesystem not found, format it
            crate::serial_println!("[mikrofs] No filesystem found, formatting...");
            return self.format();
        }
        if !Superblock::crc_ok(&sector) {
            crate::serial_println!("[mikrofs] WARNING: superblock CRC mismatch (run fsck)");
        }
        // v2 needs its extension table to fit on the disk; anything else
        // (v1, or an unknown/garbled version) mounts with the 64-slot table.
        if sb.version == MIKROFS_V2 && blockdev::sys_sector_count() >= EXT_TABLE_END {
            self.version = MIKROFS_V2;
            self.max_files = MAX_FILES_V2;
        } else {
            self.version = MIKROFS_V1;
            self.max_files = MAX_FILES_V1;
        }

        // Load file table
        crate::serial_println!(
            "[mikrofs] Loading filesystem v{} ({} files, {} slots)...",
            self.version, sb.file_count, self.max_files
        );
        self.next_data_sector = sb.next_data_sector;
        self.file_table.clear();

        let mut dropped: Vec<usize> = Vec::new();
        let mut loaded_sector = u64::MAX;
        let mut sector_ok = false;
        for i in 0..self.max_files {
            let (sector_num, offset) = slot_location(i);
            if sector_num != loaded_sector {
                sector_ok = rd(sector_num, &mut sector).is_ok();
                loaded_sector = sector_num;
            }
            if !sector_ok {
                self.file_table.push(FileEntry::new());
                continue;
            }

            let entry = FileEntry::from_bytes(&sector[offset..]);
            // A corrupt *used* entry is not trustworthy (garbage name/sector):
            // drop it to a free slot rather than expose corrupt data.
            if entry.is_used() && entry.corrupt {
                dropped.push(i);
                self.file_table.push(FileEntry::new());
            } else {
                self.file_table.push(entry);
            }
        }

        self.initialized = true;
        if !dropped.is_empty() {
            // The slots are already free in memory; clear them on disk too so
            // the table and its CRCs are consistent again (auto-repair).
            let ok = dropped.iter().all(|&i| self.commit_entries(&[i], false).is_ok());
            crate::serial_println!(
                "[mikrofs] WARNING: dropped {} corrupt file entr(ies); on-disk repair {}",
                dropped.len(), if ok { "done" } else { "FAILED" }
            );
        }
        self.purge_tmp();
        true
    }

    /// `/tmp` is RAM-only: delete anything a previous boot (or an older
    /// kernel, which persisted /tmp) left under `tmp/` on disk.
    fn purge_tmp(&mut self) {
        let mut names: Vec<String> = self
            .file_table
            .iter()
            .filter(|e| e.is_used())
            .map(|e| e.get_name())
            .filter(|n| n == "tmp" || n.starts_with("tmp/"))
            .collect();
        if names.is_empty() {
            return;
        }
        // Children before parents.
        names.sort_by(|a, b| b.matches('/').count().cmp(&a.matches('/').count()));
        let mut removed = 0usize;
        for n in &names {
            if self.delete_file(n).is_ok() {
                removed += 1;
            }
        }
        crate::serial_println!("[mikrofs] /tmp is RAM-only: purged {} stale on-disk entr(ies)", removed);
    }

    /// Check the filesystem integrity: superblock magic + CRC, per-entry
    /// CRCs and names, extents that stray outside the data regions (into
    /// metadata, the journal, fsd's partition or past the disk end),
    /// extents overlapping another entry, and orphaned children. When
    /// `repair` is set, unusable entries (corrupt / bad extent / the later of
    /// two overlapping entries) are cleared on disk (journaled) and the
    /// superblock is rewritten. Returns a report.
    pub fn fsck(&mut self, repair: bool) -> FsckReport {
        let mut report = FsckReport::default();
        let mut sector = [0u8; SECTOR_SIZE];

        if rd(SUPERBLOCK_SECTOR, &mut sector).is_ok() {
            let sb = Superblock::from_bytes(&sector);
            if sb.magic != MIKROFS_MAGIC {
                report.bad_magic = true;
            } else if !Superblock::crc_ok(&sector) {
                report.bad_superblock = true;
            }
        } else {
            report.bad_magic = true;
        }

        let disk_end = blockdev::sys_sector_count();
        let regions = self.data_regions();
        // Pass 1: decode every used slot straight from disk.
        let mut used: Vec<(usize, FileEntry)> = Vec::new();
        let mut bad: Vec<usize> = Vec::new();
        let mut loaded_sector = u64::MAX;
        let mut sector_ok = false;
        for i in 0..self.max_files {
            let (sector_num, offset) = slot_location(i);
            if sector_num != loaded_sector {
                sector_ok = rd(sector_num, &mut sector).is_ok();
                loaded_sector = sector_num;
            }
            if !sector_ok {
                continue;
            }
            let entry = FileEntry::from_bytes(&sector[offset..]);
            if !entry.is_used() {
                continue;
            }
            report.used += 1;
            if entry.corrupt || entry.name_len as usize > MAX_FILENAME_LEN || entry.name_len == 0 {
                bad.push(i);
                continue;
            }
            if !entry.is_dir() && entry.data_sectors > 0 {
                let (lo, hi) = (entry.data_sector, entry.data_sector.saturating_add(entry.data_sectors as u64));
                let inside = hi <= disk_end && regions.iter().any(|&(rlo, rhi)| lo >= rlo && hi <= rhi);
                let size_ok = entry.size <= entry.data_sectors as u64 * SECTOR_SIZE as u64;
                if !inside || !size_ok {
                    report.bad_extent += 1;
                    bad.push(i);
                    continue;
                }
            } else if !entry.is_dir() && entry.size > 0 {
                report.bad_extent += 1; // data claimed but no extent
                bad.push(i);
                continue;
            }
            used.push((i, entry));
        }

        // Pass 2: overlapping extents (sorted sweep; the later slot loses).
        let mut ext: Vec<(u64, u64, usize)> = used
            .iter()
            .filter(|(_, e)| !e.is_dir() && e.data_sectors > 0)
            .map(|(i, e)| (e.data_sector, e.data_sector + e.data_sectors as u64, *i))
            .collect();
        ext.sort_unstable();
        let mut max_end = 0u64;
        let mut max_slot = usize::MAX;
        for &(lo, hi, i) in &ext {
            if lo < max_end {
                report.overlaps += 1;
                let loser = if max_slot != usize::MAX && max_slot > i { max_slot } else { i };
                bad.push(loser);
                if loser == max_slot {
                    max_end = hi;
                    max_slot = i;
                }
                continue;
            }
            if hi > max_end {
                max_end = hi;
                max_slot = i;
            }
        }
        bad.sort_unstable();
        bad.dedup();
        report.corrupt = bad.len() as u32;

        // Pass 3 (informational): children whose parent directory is missing.
        for (i, e) in &used {
            if bad.contains(i) {
                continue;
            }
            let name = e.get_name();
            if let Some(pos) = name.rfind('/') {
                let parent = &name[..pos];
                let has_parent = used.iter().any(|(j, p)| !bad.contains(j) && p.is_dir() && p.get_name() == parent);
                if !has_parent {
                    report.orphans += 1;
                }
            }
        }

        if repair {
            for &i in &bad {
                if i < self.file_table.len() {
                    let old = core::mem::replace(&mut self.file_table[i], FileEntry::new());
                    if self.commit_entries(&[i], false).is_ok() {
                        report.repaired += 1;
                    } else {
                        self.file_table[i] = old;
                    }
                }
            }
            if report.repaired > 0 || report.bad_superblock {
                let _ = self.save_superblock();
            }
        }
        report
    }

    /// Format the filesystem. New disks get the v2 layout (512-entry table)
    /// when they are large enough for the extension table; tiny disks v1.
    pub fn format(&mut self) -> bool {
        crate::serial_println!("[mikrofs] Formatting filesystem...");
        let v2 = blockdev::sys_sector_count() >= V2_MIN_SECTORS;
        let (version, max_files) = if v2 { (MIKROFS_V2, MAX_FILES_V2) } else { (MIKROFS_V1, MAX_FILES_V1) };

        // Clear the file table(s) first, then publish the superblock.
        let empty_sector = [0u8; SECTOR_SIZE];
        for i in 0..FILE_TABLE_SECTORS {
            if wr(FILE_TABLE_START + i, &empty_sector).is_err() {
                return false;
            }
        }
        if v2 {
            for i in 0..EXT_TABLE_SECTORS {
                if wr(EXT_TABLE_START + i, &empty_sector).is_err() {
                    return false;
                }
            }
        }

        let sb = Superblock {
            magic: MIKROFS_MAGIC,
            version,
            file_count: 0,
            next_data_sector: DATA_START,
            max_files: max_files as u32,
        };
        if super::journal::write_sector_atomic(SUPERBLOCK_SECTOR, &sb.to_bytes()).is_err() {
            crate::serial_println!("[mikrofs] Cannot write superblock");
            return false;
        }

        // Initialize in-memory state
        self.version = version;
        self.max_files = max_files;
        self.file_table = (0..max_files).map(|_| FileEntry::new()).collect();
        self.next_data_sector = DATA_START;
        self.initialized = true;

        crate::serial_println!("[mikrofs] Filesystem formatted successfully (v{}, {} entries)", version, max_files);
        true
    }

    fn superblock_bytes(&self) -> [u8; SECTOR_SIZE] {
        let file_count = self.file_table.iter().filter(|e| e.is_used()).count() as u32;
        Superblock {
            magic: MIKROFS_MAGIC,
            version: self.version,
            file_count,
            next_data_sector: self.next_data_sector,
            max_files: self.max_files as u32,
        }
        .to_bytes()
    }

    /// Save superblock to disk
    fn save_superblock(&self) -> Result<(), &'static str> {
        super::journal::write_sector_atomic(SUPERBLOCK_SECTOR, &self.superblock_bytes())
    }

    /// The table sector holding slot `index`, rebuilt from the in-memory
    /// table (both entries), so a stale or corrupt on-disk neighbour is
    /// never written back.
    fn entry_sector_bytes(&self, index: usize) -> (u64, [u8; SECTOR_SIZE]) {
        let (sector_num, _) = slot_location(index);
        let first = index - index % ENTRIES_PER_SECTOR;
        let mut sector = [0u8; SECTOR_SIZE];
        for k in 0..ENTRIES_PER_SECTOR {
            let i = first + k;
            if i < self.file_table.len() && self.file_table[i].is_used() {
                let off = k * FILE_ENTRY_SIZE;
                sector[off..off + FILE_ENTRY_SIZE].copy_from_slice(&self.file_table[i].to_bytes());
            }
        }
        (sector_num, sector)
    }

    /// Persist the table sectors of `indices` (and the superblock if
    /// `with_sb`) as ONE journal transaction.
    fn commit_entries(&self, indices: &[usize], with_sb: bool) -> Result<(), &'static str> {
        let mut writes: Vec<(u64, [u8; SECTOR_SIZE])> = Vec::with_capacity(indices.len() + 1);
        for &i in indices {
            if i >= self.file_table.len() {
                return Err("Invalid index");
            }
            let (lba, buf) = self.entry_sector_bytes(i);
            if !writes.iter().any(|(l, _)| *l == lba) {
                writes.push((lba, buf));
            }
        }
        if with_sb {
            writes.push((SUPERBLOCK_SECTOR, self.superblock_bytes()));
        }
        super::journal::write_sectors_atomic(&writes)
    }

    /// Save a file entry to disk
    fn save_file_entry(&self, index: usize) -> Result<(), &'static str> {
        self.commit_entries(&[index], false)
    }

    /// Sectors reserved for metadata (boot area, quota, superblock, tables)
    /// and the journal — everything that is never file data.
    pub fn reserved_sectors(&self) -> u64 {
        let journal = 1 + super::journal::JOURNAL_LOG_SECTORS;
        let ext = if self.version == MIKROFS_V2 { EXT_TABLE_SECTORS } else { 0 };
        DATA_START + journal + ext
    }

    /// Table slots this volume has.
    pub fn capacity(&self) -> usize {
        self.max_files
    }

    fn validate_entry_name(path: &str) -> Result<(), &'static str> {
        if path.is_empty() || path.starts_with('/') || path.len() > MAX_FILENAME_LEN {
            return Err("Invalid filename");
        }
        Ok(())
    }

    fn create_entry(&mut self, path: &str, is_dir: bool) -> Result<(), &'static str> {
        if !self.initialized {
            return Err("Filesystem not initialized");
        }
        Self::validate_entry_name(path)?;

        if self.find_file(path).is_some() {
            return Err("Entry already exists");
        }

        let free_index = self.file_table.iter().position(|e| !e.is_used())
            .ok_or("No free file entries")?;

        let mut entry = FileEntry::new();
        entry.flags = if is_dir {
            FILE_FLAG_USED | FILE_FLAG_DIRECTORY
        } else {
            FILE_FLAG_USED
        };
        entry.set_name(path);
        entry.size = 0;
        entry.data_sector = if is_dir { 0 } else { self.next_data_sector };
        entry.data_sectors = 0;
        let now = crate::drivers::rtc::unix_secs() as u32;
        entry.atime = now;
        entry.ctime = now;
        entry.mtime = now;

        self.file_table[free_index] = entry;

        // Entry + superblock (file count) commit as one transaction.
        if let Err(e) = self.commit_entries(&[free_index], true) {
            self.file_table[free_index] = FileEntry::new();
            return Err(e);
        }

        if is_dir {
            crate::serial_println!("[mikrofs] Created directory: {}", path);
        } else {
            crate::klog!(Debug, "mikrofs", "Created file: {}", path);
        }
        Ok(())
    }

    /// Create a new file
    pub fn create_file(&mut self, path: &str) -> Result<(), &'static str> {
        self.create_entry(path, false)
    }

    /// Create a new directory
    pub fn create_dir(&mut self, path: &str) -> Result<(), &'static str> {
        self.create_entry(path, true)
    }

    /// Data regions MikroFS may allocate from, as `[start, end)` sectors:
    /// below the journal, between the journal and fsd's partition, and after
    /// fsd's partition to the end of the disk.
    /// On v2 the second region starts after the extension table.
    fn data_regions(&self) -> [(u64, u64); 3] {
        let disk_end = blockdev::sys_sector_count();
        let (fsd_lo, fsd_hi) = crate::drivers::ata::fsd_partition();
        let after_meta = if self.version == MIKROFS_V2 { EXT_TABLE_END } else { JOURNAL_END };
        [
            (DATA_START, super::journal::JOURNAL_START),
            (after_meta, fsd_lo.max(after_meta)),
            (fsd_hi.max(after_meta), disk_end),
        ]
    }

    /// First-fit allocation of `n` contiguous sectors in a gap between the
    /// live extents of every used entry. Derived from the file table itself,
    /// so it can't go stale across a crash, and space freed by rewrites or
    /// deletes is reused (the old bump pointer leaked it and, unbounded, ran
    /// into the journal after ~190 KiB).
    fn alloc_extent(&self, n: u64) -> Option<u64> {
        let mut used: Vec<(u64, u64)> = self
            .file_table
            .iter()
            .filter(|e| e.is_used() && !e.is_dir() && e.data_sectors > 0)
            // Saturating: extents are read from disk and may be garbage.
            .map(|e| (e.data_sector, e.data_sector.saturating_add(e.data_sectors as u64)))
            .collect();
        used.sort_unstable();
        for (lo, hi) in self.data_regions() {
            let mut cur = lo;
            for &(s, e) in used.iter().filter(|&&(s, e)| e > lo && s < hi) {
                if s >= cur.saturating_add(n) {
                    break;
                }
                cur = cur.max(e);
            }
            if cur.saturating_add(n) <= hi {
                return Some(cur);
            }
        }
        None
    }

    /// Write data to a file. Copy-on-write: the new contents go to a freshly
    /// allocated (free) extent, written directly — nothing references those
    /// sectors yet, so they need no journaling — and then the entry update
    /// plus the superblock commit as ONE journal transaction (the commit
    /// point). A crash or I/O error leaves either the old or the new file
    /// intact, never a torn mix; in-memory state changes only after commit.
    pub fn write_file(&mut self, path: &str, data: &[u8]) -> Result<(), &'static str> {
        if !self.initialized {
            return Err("Filesystem not initialized");
        }

        let index = self.find_file(path).ok_or("File not found")?;
        if self.file_table[index].is_dir() {
            return Err("Is a directory");
        }

        let sectors_needed = ((data.len() + SECTOR_SIZE - 1) / SECTOR_SIZE) as u32;
        let base_sector = if sectors_needed == 0 {
            0
        } else {
            self.alloc_extent(sectors_needed as u64).ok_or("No space left on disk")?
        };
        let encrypted = self.file_table[index].is_encrypted();

        // Write data sectors. For encrypted files each 512-byte sector is
        // XTS-AES encrypted in place (tweak = absolute sector number) with the
        // CURRENT cipher version (AES-256-XTS) before it hits the journal/disk,
        // so plaintext never reaches storage and legacy v1 files upgrade here.
        let cipher = super::encrypt::CipherVersion::CURRENT;
        let mut offset = 0;
        for i in 0..sectors_needed {
            let mut sector = [0u8; SECTOR_SIZE];
            let end = core::cmp::min(offset + SECTOR_SIZE, data.len());
            sector[..end - offset].copy_from_slice(&data[offset..end]);
            if encrypted {
                super::encrypt::encrypt_sector_active_v(cipher, base_sector + i as u64, &mut sector)?;
            }
            wr(base_sector + i as u64, &sector)?;
            offset = end;
        }

        // Commit: point the entry at the new extent. On failure, restore it.
        let old = self.file_table[index].clone();
        {
            let entry = &mut self.file_table[index];
            entry.data_sector = base_sector;
            entry.data_sectors = sectors_needed;
            entry.size = data.len() as u64;
            // A content write advances both mtime and ctime (and access time).
            let now = crate::drivers::rtc::unix_secs() as u32;
            entry.mtime = now;
            entry.ctime = now;
            entry.atime = now;
            // Record which cipher version the new sectors were written with.
            if encrypted && cipher == super::encrypt::CipherVersion::V2Aes256Xts {
                entry.flags |= FILE_FLAG_XTS_V2;
            } else {
                entry.flags &= !FILE_FLAG_XTS_V2;
            }
        }
        // Informational only now (allocation is derived from the table).
        let old_next = self.next_data_sector;
        self.next_data_sector = self.next_data_sector.max(base_sector + sectors_needed as u64);
        if let Err(e) = self.commit_entries(&[index], true) {
            self.file_table[index] = old;
            self.next_data_sector = old_next;
            return Err(e);
        }

        Ok(())
    }

    /// Read data from a file
    pub fn read_file(&self, path: &str) -> Result<Vec<u8>, &'static str> {
        if !self.initialized {
            return Err("Filesystem not initialized");
        }

        let index = self.find_file(path).ok_or("File not found")?;
        let entry = &self.file_table[index];
        if entry.is_dir() {
            return Err("Is a directory");
        }
        
        if entry.size == 0 {
            return Ok(Vec::new());
        }
        
        // The entry comes straight from disk: a size its extent can't hold, or
        // one too big to allocate, would otherwise abort the kernel (OOM or
        // capacity overflow) during boot hydration.
        if entry.size > entry.data_sectors as u64 * SECTOR_SIZE as u64 {
            return Err("Corrupt file entry (size exceeds extent)");
        }
        let encrypted = entry.is_encrypted();
        // Read-old/write-new: decrypt with the version the file was written with.
        let cipher = entry.cipher_version();
        let mut data = Vec::new();
        data.try_reserve_exact(entry.size as usize).map_err(|_| "File too large to load")?;
        let mut sector = [0u8; SECTOR_SIZE];
        let mut remaining = entry.size as usize;

        for i in 0..entry.data_sectors {
            rd(entry.data_sector + i as u64, &mut sector)?;
            if encrypted {
                // Fails with a clear error if the volume is locked (no key),
                // which callers (incl. boot hydration) treat as "skip".
                super::encrypt::decrypt_sector_active_v(cipher, entry.data_sector + i as u64, &mut sector)?;
            }
            let to_copy = core::cmp::min(remaining, SECTOR_SIZE);
            data.extend_from_slice(&sector[..to_copy]);
            remaining -= to_copy;
            if remaining == 0 {
                break;
            }
        }

        Ok(data)
    }

    /// Set or clear the on-disk encryption flag for a file and persist it.
    pub fn set_encrypted(&mut self, path: &str, enc: bool) -> Result<(), &'static str> {
        let index = self.find_file(path).ok_or("File not found")?;
        if self.file_table[index].is_dir() {
            return Err("Is a directory");
        }
        if enc {
            self.file_table[index].flags |= FILE_FLAG_ENCRYPTED;
        } else {
            self.file_table[index].flags &= !(FILE_FLAG_ENCRYPTED | FILE_FLAG_XTS_V2);
        }
        self.save_file_entry(index)
    }

    /// Whether a file's data is stored encrypted.
    pub fn is_encrypted(&self, path: &str) -> Result<bool, &'static str> {
        let index = self.find_file(path).ok_or("File not found")?;
        Ok(self.file_table[index].is_encrypted())
    }

    /// Modification time (Unix seconds) of a file, if present.
    pub fn mtime(&self, path: &str) -> Option<u32> {
        self.find_file(path).map(|i| self.file_table[i].mtime)
    }

    /// Access time (Unix seconds) of a file, if present.
    pub fn atime(&self, path: &str) -> Option<u32> {
        self.find_file(path).map(|i| self.file_table[i].atime)
    }

    /// Status-change time (Unix seconds) of a file, if present.
    pub fn ctime(&self, path: &str) -> Option<u32> {
        self.find_file(path).map(|i| self.file_table[i].ctime)
    }

    /// relatime: advance the access time only when the stored atime predates the
    /// last content/metadata change (or is unknown), bounding disk writes to at
    /// most one per read-after-modify. Returns true if it persisted an update.
    pub fn touch_atime_relatime(&mut self, path: &str, now: u32) -> bool {
        let Some(index) = self.find_file(path) else { return false; };
        let e = &self.file_table[index];
        if e.atime == 0 || e.atime < e.mtime || e.atime < e.ctime {
            self.file_table[index].atime = now;
            let _ = self.save_file_entry(index);
            return true;
        }
        false
    }

    /// Stamp the status-change (ctime) time after a metadata change, and persist.
    pub fn touch_ctime(&mut self, path: &str, now: u32) -> Result<(), &'static str> {
        let index = self.find_file(path).ok_or("File not found")?;
        self.file_table[index].ctime = now;
        self.save_file_entry(index)
    }

    /// Delete a file
    pub fn delete_file(&mut self, path: &str) -> Result<(), &'static str> {
        if !self.initialized {
            return Err("Filesystem not initialized");
        }

        let index = self.find_file(path).ok_or("File not found")?;
        if self.file_table[index].is_dir() {
            let mut prefix = String::from(path.trim_end_matches('/'));
            prefix.push('/');
            if self.file_table.iter().any(|e| e.is_used() && e.get_name().starts_with(&prefix)) {
                return Err("Directory not empty");
            }
        }
        
        // Clear entry; entry + superblock commit as one transaction.
        let old = core::mem::replace(&mut self.file_table[index], FileEntry::new());
        if let Err(e) = self.commit_entries(&[index], true) {
            self.file_table[index] = old;
            return Err(e);
        }
        
        crate::klog!(Debug, "mikrofs", "Deleted entry: {}", path);
        Ok(())
    }

    /// Check if file exists
    pub fn exists(&self, path: &str) -> bool {
        self.find_file(path).is_some()
    }

    /// Check if an entry is a directory
    pub fn is_dir(&self, path: &str) -> Result<bool, &'static str> {
        let index = self.find_file(path).ok_or("File not found")?;
        Ok(self.file_table[index].is_dir())
    }

    /// Find file index by path
    fn find_file(&self, path: &str) -> Option<usize> {
        self.file_table.iter().position(|e| e.is_used() && e.get_name() == path)
    }

    /// List all files
    pub fn list_files(&self) -> Vec<(String, u64)> {
        self.file_table.iter()
            .filter(|e| e.is_used())
            .map(|e| (e.get_name(), e.size))
            .collect()
    }

    /// Get file count
    pub fn file_count(&self) -> usize {
        self.file_table.iter().filter(|e| e.is_used()).count()
    }

    /// Check if initialized
    pub fn is_initialized(&self) -> bool {
        self.initialized
    }

    /// Get file attributes
    pub fn get_attributes(&self, path: &str) -> Result<FileAttributes, &'static str> {
        if !self.initialized {
            return Err("Filesystem not initialized");
        }
        let index = self.find_file(path).ok_or("File not found")?;
        Ok(self.file_table[index].get_attributes())
    }

    /// Set file attributes and persist to disk
    pub fn set_attributes(&mut self, path: &str, attrs: &FileAttributes) -> Result<(), &'static str> {
        if !self.initialized {
            return Err("Filesystem not initialized");
        }
        let index = self.find_file(path).ok_or("File not found")?;
        let old = self.file_table[index].clone();
        self.file_table[index].set_attributes(attrs);
        if let Err(e) = self.save_file_entry(index) {
            self.file_table[index] = old;
            return Err(e);
        }
        crate::klog!(Debug, "mikrofs", "Saved attributes for: {}", path);
        Ok(())
    }

    /// List all files with their attributes
    pub fn list_files_with_attrs(&self) -> Vec<(String, u64, FileAttributes)> {
        self.file_table.iter()
            .filter(|e| e.is_used())
            .map(|e| (e.get_name(), e.size, e.get_attributes()))
            .collect()
    }

    /// List all persistent entries with their type and attributes
    pub fn list_entries_with_attrs(&self) -> Vec<MikroFsEntry> {
        self.file_table.iter()
            .filter(|e| e.is_used())
            .map(|e| MikroFsEntry {
                name: e.get_name(),
                size: e.size,
                attrs: e.get_attributes(),
                is_dir: e.is_dir(),
                is_symlink: e.is_symlink(),
                is_hardlink: e.is_hardlink(),
            })
            .collect()
    }

    /// Set or clear the symlink flag for an entry and persist it.
    pub fn set_symlink(&mut self, path: &str, sym: bool) -> Result<(), &'static str> {
        let index = self.find_file(path).ok_or("File not found")?;
        if sym {
            self.file_table[index].flags |= FILE_FLAG_SYMLINK;
        } else {
            self.file_table[index].flags &= !FILE_FLAG_SYMLINK;
        }
        self.save_file_entry(index)
    }

    /// Set or clear the hardlink flag for an entry and persist it.
    pub fn set_hardlink(&mut self, path: &str, hard: bool) -> Result<(), &'static str> {
        let index = self.find_file(path).ok_or("File not found")?;
        if hard {
            self.file_table[index].flags |= FILE_FLAG_HARDLINK;
        } else {
            self.file_table[index].flags &= !FILE_FLAG_HARDLINK;
        }
        self.save_file_entry(index)
    }
}

lazy_static! {
    pub static ref MIKROFS: Mutex<MikroFs> = Mutex::new(MikroFs::new());
}

/// Initialize the persistent filesystem
pub fn init() -> bool {
    MIKROFS.lock().init()
}

/// Create a persistent file
pub fn create_file(path: &str) -> Result<(), &'static str> {
    MIKROFS.lock().create_file(path)
}

/// Create a persistent directory
pub fn create_dir(path: &str) -> Result<(), &'static str> {
    MIKROFS.lock().create_dir(path)
}

/// Write to a persistent file
pub fn write_file(path: &str, data: &[u8]) -> Result<(), &'static str> {
    MIKROFS.lock().write_file(path, data)
}

/// Read from a persistent file
pub fn read_file(path: &str) -> Result<Vec<u8>, &'static str> {
    MIKROFS.lock().read_file(path)
}

/// Delete a persistent file
pub fn delete_file(path: &str) -> Result<(), &'static str> {
    MIKROFS.lock().delete_file(path)
}

/// Check if file exists
pub fn exists(path: &str) -> bool {
    MIKROFS.lock().exists(path)
}

/// Check if a persistent entry is a directory
pub fn is_dir(path: &str) -> Result<bool, &'static str> {
    MIKROFS.lock().is_dir(path)
}

/// List all persistent files
pub fn list_files() -> Vec<(String, u64)> {
    MIKROFS.lock().list_files()
}

/// Sectors that are never file data (metadata + journal [+ v2 table]).
pub fn reserved_sectors() -> u64 {
    MIKROFS.lock().reserved_sectors()
}

/// Table slots of the mounted volume (64 on v1, 512 on v2).
pub fn capacity() -> usize {
    MIKROFS.lock().capacity()
}

/// Run a filesystem integrity check (CRCs + sanity). `repair` clears corrupt
/// entries on disk. Returns the report.
pub fn fsck(repair: bool) -> FsckReport {
    MIKROFS.lock().fsck(repair)
}

/// Modification time (Unix seconds) of a persistent file, if present.
pub fn mtime(path: &str) -> Option<u32> {
    MIKROFS.lock().mtime(path)
}

/// Access time (Unix seconds) of a persistent file, if present.
pub fn atime(path: &str) -> Option<u32> {
    MIKROFS.lock().atime(path)
}

/// Status-change time (Unix seconds) of a persistent file, if present.
pub fn ctime(path: &str) -> Option<u32> {
    MIKROFS.lock().ctime(path)
}

/// relatime access-time update (persists at most one write per read-after-modify).
pub fn touch_atime(path: &str, now: u32) -> bool {
    MIKROFS.lock().touch_atime_relatime(path, now)
}

/// Stamp the status-change time after a metadata change (chmod/chown/rename).
pub fn touch_ctime(path: &str, now: u32) -> Result<(), &'static str> {
    MIKROFS.lock().touch_ctime(path, now)
}

/// Set/clear the symlink flag on a persistent entry.
pub fn set_symlink(path: &str, sym: bool) -> Result<(), &'static str> {
    MIKROFS.lock().set_symlink(path, sym)
}

/// Set/clear the hardlink flag on a persistent entry.
pub fn set_hardlink(path: &str, hard: bool) -> Result<(), &'static str> {
    MIKROFS.lock().set_hardlink(path, hard)
}

/// Get attributes for a file
pub fn get_attributes(path: &str) -> Result<FileAttributes, &'static str> {
    MIKROFS.lock().get_attributes(path)
}

/// Mark/unmark a persistent file as encrypted-on-disk.
pub fn set_encrypted(path: &str, enc: bool) -> Result<(), &'static str> {
    MIKROFS.lock().set_encrypted(path, enc)
}

/// Whether a persistent file's data is stored encrypted.
pub fn is_encrypted(path: &str) -> Result<bool, &'static str> {
    MIKROFS.lock().is_encrypted(path)
}

/// Set and persist attributes for a file
pub fn set_attributes(path: &str, attrs: &FileAttributes) -> Result<(), &'static str> {
    MIKROFS.lock().set_attributes(path, attrs)
}

/// List all files with their attributes
pub fn list_files_with_attrs() -> Vec<(String, u64, FileAttributes)> {
    MIKROFS.lock().list_files_with_attrs()
}

/// List all persistent entries with type and attributes
pub fn list_entries_with_attrs() -> Vec<MikroFsEntry> {
    MIKROFS.lock().list_entries_with_attrs()
}

/// Read the reserved quota-table sector (raw 512 bytes). Returns zeros if the
/// disk read fails (treated as "no persisted quotas").
pub fn read_quota_sector() -> [u8; SECTOR_SIZE] {
    let mut sector = [0u8; SECTOR_SIZE];
    let _ = rd(QUOTA_SECTOR, &mut sector);
    sector
}

/// Write the reserved quota-table sector (raw 512 bytes), journalled.
pub fn write_quota_sector(sector: &[u8; SECTOR_SIZE]) -> Result<(), &'static str> {
    super::journal::write_sector_atomic(QUOTA_SECTOR, sector)
}
