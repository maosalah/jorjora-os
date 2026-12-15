//! Filesystem Quotas
//!
//! Tracks disk space usage per user (UID) and enforces configurable hard
//! and soft limits on:
//!  - Blocks (1 block = 4 KiB)
//!  - Inodes (files + directories)

use alloc::collections::BTreeMap;
use alloc::vec::Vec;
use spin::Mutex;
use lazy_static::lazy_static;

// ── Constants ─────────────────────────────────────────────────────────────
pub const BLOCK_SIZE: u64 = 4096;

// ============================================================
// Quota limits for one user
// ============================================================

#[derive(Debug, Clone)]
pub struct QuotaLimits {
    /// Hard block limit (bytes; 0 = unlimited)
    pub block_hard:  u64,
    /// Soft block limit (bytes; 0 = unlimited)
    pub block_soft:  u64,
    /// Hard inode limit (0 = unlimited)
    pub inode_hard:  u64,
    /// Soft inode limit (0 = unlimited)
    pub inode_soft:  u64,
}

impl QuotaLimits {
    pub fn unlimited() -> Self {
        QuotaLimits { block_hard: 0, block_soft: 0, inode_hard: 0, inode_soft: 0 }
    }
    pub fn for_user(block_soft_mb: u64, block_hard_mb: u64, inode_soft: u64, inode_hard: u64) -> Self {
        QuotaLimits {
            block_soft: block_soft_mb * 1024 * 1024,
            block_hard: block_hard_mb * 1024 * 1024,
            inode_soft,
            inode_hard,
        }
    }
}

// ============================================================
// Usage record for one user
// ============================================================

#[derive(Debug, Clone, Default)]
pub struct QuotaUsage {
    pub bytes_used:  u64,
    pub inodes_used: u64,
    /// Grace period expiry ticks for soft limit (0 = not exceeded)
    pub block_grace: u64,
    pub inode_grace: u64,
}

// ============================================================
// Per-user quota entry
// ============================================================

#[derive(Debug, Clone)]
pub struct QuotaEntry {
    pub uid:    u32,
    pub limits: QuotaLimits,
    pub usage:  QuotaUsage,
}

// ============================================================
// Quota manager
// ============================================================

/// Grace period in timer ticks (7 days × 86400 s × ~18 ticks/s)
const GRACE_TICKS: u64 = 7 * 86400 * 18;

pub struct QuotaManager {
    entries: BTreeMap<u32 /* uid */, QuotaEntry>,
    enabled: bool,
}

impl QuotaManager {
    fn new() -> Self {
        QuotaManager { entries: BTreeMap::new(), enabled: false }
    }

    pub fn enable(&mut self) { self.enabled = true; }
    pub fn disable(&mut self) { self.enabled = false; }
    pub fn is_enabled(&self) -> bool { self.enabled }
    pub fn get_usage_for(&self, uid: u32) -> Option<QuotaUsage> {
        self.entries.get(&uid).map(|e| e.usage.clone())
    }

    // ── Limit management ─────────────────────────────────────────────────

    pub fn set_limits(&mut self, uid: u32, limits: QuotaLimits) {
        let entry = self.entries.entry(uid).or_insert_with(|| QuotaEntry {
            uid, limits: QuotaLimits::unlimited(), usage: QuotaUsage::default(),
        });
        entry.limits = limits;
    }

    pub fn get_entry(&self, uid: u32) -> Option<&QuotaEntry> {
        self.entries.get(&uid)
    }

    // ── Allocation checks ─────────────────────────────────────────────────

    /// Check whether `uid` may allocate `bytes` more.
    /// Returns Err if the hard limit is (or would be) exceeded.
    pub fn check_alloc(&self, uid: u32, bytes: u64) -> Result<(), &'static str> {
        if !self.enabled { return Ok(()); }
        if let Some(e) = self.entries.get(&uid) {
            let after = e.usage.bytes_used + bytes;
            if e.limits.block_hard > 0 && after > e.limits.block_hard {
                return Err("disk quota exceeded (blocks)");
            }
        }
        Ok(())
    }

    pub fn check_inode(&self, uid: u32) -> Result<(), &'static str> {
        if !self.enabled { return Ok(()); }
        if let Some(e) = self.entries.get(&uid) {
            if e.limits.inode_hard > 0 && e.usage.inodes_used + 1 > e.limits.inode_hard {
                return Err("disk quota exceeded (inodes)");
            }
        }
        Ok(())
    }

    // ── Accounting ────────────────────────────────────────────────────────

    pub fn add_usage(&mut self, uid: u32, bytes: u64, inodes: i64) {
        let entry = self.entries.entry(uid).or_insert_with(|| QuotaEntry {
            uid, limits: QuotaLimits::unlimited(), usage: QuotaUsage::default(),
        });
        entry.usage.bytes_used = entry.usage.bytes_used.saturating_add(bytes);
        if inodes > 0 {
            entry.usage.inodes_used = entry.usage.inodes_used.saturating_add(inodes as u64);
        } else {
            entry.usage.inodes_used = entry.usage.inodes_used.saturating_sub((-inodes) as u64);
        }

        // Check soft limit and set grace period if needed
        let ticks = crate::kernel::interrupts::get_ticks();
        let limits = &entry.limits;
        let usage  = &mut entry.usage;

        if limits.block_soft > 0 && usage.bytes_used > limits.block_soft && usage.block_grace == 0 {
            usage.block_grace = ticks + GRACE_TICKS;
        }
        if limits.block_soft > 0 && usage.bytes_used <= limits.block_soft {
            usage.block_grace = 0;
        }
        if limits.inode_soft > 0 && usage.inodes_used > limits.inode_soft && usage.inode_grace == 0 {
            usage.inode_grace = ticks + GRACE_TICKS;
        }
        if limits.inode_soft > 0 && usage.inodes_used <= limits.inode_soft {
            usage.inode_grace = 0;
        }
    }

    pub fn remove_usage(&mut self, uid: u32, bytes: u64) {
        if let Some(e) = self.entries.get_mut(&uid) {
            e.usage.bytes_used = e.usage.bytes_used.saturating_sub(bytes);
            if e.usage.bytes_used == 0 { e.usage.inodes_used = 0; }
        }
    }

    pub fn list(&self) -> Vec<&QuotaEntry> {
        self.entries.values().collect()
    }

    // ── Persistence (on-disk quota table) ─────────────────────────────────

    /// Serialize the quota table into one 512-byte sector:
    ///   magic "QUOT" | version | count | reserved | records[..] | CRC32@508
    /// Each record is 52 bytes: uid(4) + 6×u64 (limits + usage). Usage grace
    /// fields are tick-based, so they are recomputed after reboot, not stored.
    fn serialize(&self) -> [u8; SECTOR_SIZE] {
        let mut buf = [0u8; SECTOR_SIZE];
        buf[0..4].copy_from_slice(&QUOTA_MAGIC.to_le_bytes());
        buf[4..8].copy_from_slice(&QUOTA_VERSION.to_le_bytes());
        let mut n = 0u32;
        let mut off = QUOTA_HDR_LEN;
        for e in self.entries.values() {
            if off + QUOTA_REC_LEN > QUOTA_CRC_OFF {
                crate::serial_println!("[quota] table full: {} user(s) not persisted", self.entries.len() as u32 - n);
                break;
            }
            buf[off..off + 4].copy_from_slice(&e.uid.to_le_bytes());
            let fields = [
                e.limits.block_hard, e.limits.block_soft,
                e.limits.inode_hard, e.limits.inode_soft,
                e.usage.bytes_used,  e.usage.inodes_used,
            ];
            for (i, v) in fields.iter().enumerate() {
                let p = off + 4 + i * 8;
                buf[p..p + 8].copy_from_slice(&v.to_le_bytes());
            }
            off += QUOTA_REC_LEN;
            n += 1;
        }
        buf[8..12].copy_from_slice(&n.to_le_bytes());
        let crc = crate::servers::mikrofs::crc32(&buf[..QUOTA_CRC_OFF]);
        buf[QUOTA_CRC_OFF..SECTOR_SIZE].copy_from_slice(&crc.to_le_bytes());
        buf
    }

    /// Replace the in-memory table from a serialized sector. Returns the number
    /// of restored entries, or None if the sector is empty/invalid.
    fn load_from_bytes(&mut self, buf: &[u8; SECTOR_SIZE]) -> Option<u32> {
        if u32::from_le_bytes(buf[0..4].try_into().ok()?) != QUOTA_MAGIC {
            return None; // no quota table written yet
        }
        let stored = u32::from_le_bytes(buf[QUOTA_CRC_OFF..SECTOR_SIZE].try_into().ok()?);
        if stored != 0 && stored != crate::servers::mikrofs::crc32(&buf[..QUOTA_CRC_OFF]) {
            crate::serial_println!("[quota] table CRC mismatch — ignoring");
            return None;
        }
        let count = u32::from_le_bytes(buf[8..12].try_into().ok()?);
        self.entries.clear();
        let mut off = QUOTA_HDR_LEN;
        for _ in 0..count {
            if off + QUOTA_REC_LEN > QUOTA_CRC_OFF {
                break;
            }
            let uid = u32::from_le_bytes(buf[off..off + 4].try_into().ok()?);
            let rd = |i: usize| -> u64 {
                let p = off + 4 + i * 8;
                u64::from_le_bytes(buf[p..p + 8].try_into().unwrap_or([0; 8]))
            };
            self.entries.insert(uid, QuotaEntry {
                uid,
                limits: QuotaLimits {
                    block_hard: rd(0), block_soft: rd(1),
                    inode_hard: rd(2), inode_soft: rd(3),
                },
                usage: QuotaUsage {
                    bytes_used: rd(4), inodes_used: rd(5),
                    block_grace: 0, inode_grace: 0,
                },
            });
            off += QUOTA_REC_LEN;
        }
        Some(count)
    }
}

use crate::drivers::ata::SECTOR_SIZE;

const QUOTA_MAGIC: u32 = 0x544F_5551;   // "QUOT" little-endian
const QUOTA_VERSION: u32 = 1;
const QUOTA_HDR_LEN: usize = 12;        // magic + version + count
const QUOTA_REC_LEN: usize = 4 + 6 * 8; // uid + 6×u64 = 52
const QUOTA_CRC_OFF: usize = SECTOR_SIZE - 4; // 508

/// Persist the quota table to disk. Cheap (one journalled sector write); called
/// after any mutation so limits + usage survive reboot.
pub fn persist() {
    let bytes = QUOTA.lock().serialize();
    if let Err(e) = crate::servers::mikrofs::write_quota_sector(&bytes) {
        crate::serial_println!("[quota] persist failed: {}", e);
    }
}

/// Restore the quota table from disk at boot. No-op if no table is present.
pub fn restore() {
    let bytes = crate::servers::mikrofs::read_quota_sector();
    let restored = QUOTA.lock().load_from_bytes(&bytes);
    match restored {
        Some(n) => crate::serial_println!("[quota] restored {} user(s) from disk", n),
        None => crate::serial_println!("[quota] no persisted table (using defaults)"),
    }
}

lazy_static! {
    pub static ref QUOTA: Mutex<QuotaManager> = Mutex::new(QuotaManager::new());
}

// ============================================================
// Public API
// ============================================================

pub fn init() {
    let mut q = QUOTA.lock();
    q.enable();
    // Default limits: root (uid=0) unlimited, others 1 GiB / 100k inodes
    q.set_limits(0, QuotaLimits::unlimited());
    crate::serial_println!("[quota] Filesystem quotas enabled");
}

pub fn set_limits(uid: u32, block_soft_mb: u64, block_hard_mb: u64) {
    QUOTA.lock().set_limits(uid, QuotaLimits::for_user(block_soft_mb, block_hard_mb, 100_000, 110_000));
    persist();
}

pub fn check_alloc(uid: u32, bytes: u64) -> Result<(), &'static str> {
    QUOTA.lock().check_alloc(uid, bytes)
}

pub fn check_inode(uid: u32) -> Result<(), &'static str> {
    QUOTA.lock().check_inode(uid)
}

pub fn add_usage(uid: u32, bytes: u64, inodes: i64) {
    QUOTA.lock().add_usage(uid, bytes, inodes);
    persist();
}

pub fn remove_usage(uid: u32, bytes: u64) {
    QUOTA.lock().remove_usage(uid, bytes);
    persist();
}

pub fn get_usage(uid: u32) -> Option<QuotaUsage> {
    QUOTA.lock().get_usage_for(uid)
}
