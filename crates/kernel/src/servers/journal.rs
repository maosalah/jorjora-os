//! Journaling Filesystem Layer
//!
//! Implements a write-ahead log (WAL / journal) on top of MikroFS.
//! Every metadata and data write is first written to the journal;
//! after the journal entry is committed the actual block is updated.
//! On crash recovery the journal is replayed to restore consistency.
//!
//! Journal layout (sits in a dedicated region of the disk):
//!   Sector JOURNAL_START     : Journal superblock
//!   Sectors JOURNAL_START+1  : Journal entries (circular log)
//!   …
//!   Sector JOURNAL_START+LOG_SECTORS-1
//!
//! Transaction protocol (one multi-sector transaction per filesystem update):
//!   1. If the previous transaction was fully applied to its home sectors
//!      (checkpointed), the log is logically empty: `tail = head`.
//!   2. Append BeginTx, one WriteBlock (header + payload sector) per target
//!      sector, and CommitTx — all checksummed. The space for the whole
//!      transaction is checked up front: the log never overwrites live
//!      records, so `tail` only ever moves to `head` (always a record
//!      boundary — the old one-sector-at-a-time tail bump could land on a
//!      payload sector and make recovery misparse the log).
//!   3. Persist the superblock with the new `head`: the commit point.
//!   4. Write every target sector home; on success the transaction is
//!      checkpointed. A failed home write leaves it in the log; the next
//!      commit retries it (`checkpoint`) and boot-time recovery replays it.
//!
//! All I/O goes through the block layer's system disk
//! (`drivers::blockdev::sys_*`), never the ATA driver directly.

use alloc::vec::Vec;
use spin::Mutex;
use lazy_static::lazy_static;
use crate::drivers::blockdev::{sys_read_sector, sys_write_sector, SECTOR_SIZE};

// ── Journal disk layout ───────────────────────────────────────────────────
/// Start sector of the journal (after mikrofs data area; safe for QEMU 512 MiB image)
pub const JOURNAL_START:      u64 = 512;
/// Number of sectors for the circular log (512 * 512 = 256 KiB)
pub const JOURNAL_LOG_SECTORS: u64 = 512;
/// Journal magic
const JOURNAL_MAGIC: u32 = 0x4A524E4C; // "JRNL"
const JOURNAL_VERSION: u32 = 2;
const ENTRY_TYPE_OFFSET: usize = 0;
const FLAGS_OFFSET: usize = 1;
const SEQ_OFFSET: usize = 2;
const TX_OFFSET: usize = 10;
const TARGET_OFFSET: usize = 18;
const DATA_LEN_OFFSET: usize = 26;
const CHECKSUM_OFFSET: usize = 30;
const INLINE_PAYLOAD_OFFSET: usize = 34;
const INLINE_PAYLOAD_MAX: usize = SECTOR_SIZE - INLINE_PAYLOAD_OFFSET;

// ── Entry types ───────────────────────────────────────────────────────────
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub enum JournalEntryType {
    Nop        = 0,
    BeginTx    = 1,
    CommitTx   = 2,
    AbortTx    = 3,
    WriteBlock = 4, // metadata or data write
    DeleteFile = 5,
    CreateFile = 6,
    RenameFile = 7,
}

// ── On-disk structures ────────────────────────────────────────────────────

/// Journal superblock (one sector)
#[repr(C)]
#[derive(Clone)]
#[allow(dead_code)]
struct JournalSuperblock {
    magic:   u32,
    version: u32,
    /// Next write offset (in sectors from JOURNAL_START+1)
    head:    u32,
    /// Oldest unrecovered entry offset
    tail:    u32,
    /// Sequence number of the last committed transaction
    last_committed_seq: u64,
    _pad: [u8; SECTOR_SIZE - 24],
}

/// Journal entry header (fits in one sector; data follows inline)
#[repr(C)]
#[derive(Clone)]
pub struct JournalEntryHeader {
    pub entry_type: u8,
    pub flags:      u8,
    _pad:           u16,
    pub seq:        u64,
    pub tx_id:      u64,
    /// Target disk sector (for WriteBlock)
    pub target_sector: u64,
    /// Length of payload data (0 or SECTOR_SIZE)
    pub data_len:   u32,
    pub checksum:   u32,
    _pad2:          [u8; SECTOR_SIZE - 34],
}

// ── In-memory journal state ───────────────────────────────────────────────

#[derive(Debug, Clone)]
pub struct JournalEntry {
    pub entry_type: JournalEntryType,
    pub seq:        u64,
    pub tx_id:      u64,
    pub target_sector: u64,
    pub data:       Vec<u8>,
}

pub struct Journal {
    pub enabled:      bool,
    head:             u32,
    tail:             u32,
    next_seq:         u64,
    next_tx_id:       u64,
    current_tx:       Option<u64>,
    /// Buffered entries for current transaction (committed in one flush)
    tx_buffer:        Vec<JournalEntry>,
    pub last_committed_seq: u64,
    /// Every committed transaction in `tail..head` has reached its home
    /// sectors, so the next commit may reclaim the log (`tail = head`).
    checkpointed:     bool,
}

fn journal_sector(index: u32) -> u64 {
    JOURNAL_START + 1 + (index as u64 % JOURNAL_LOG_SECTORS)
}

fn next_index(index: u32) -> u32 {
    ((index as u64 + 1) % JOURNAL_LOG_SECTORS) as u32
}

/// Log sectors one record occupies (WriteBlock = header + payload sector).
fn entry_sectors(entry_type: JournalEntryType) -> u32 {
    if entry_type == JournalEntryType::WriteBlock { 2 } else { 1 }
}

/// Flags byte marking a kernel-event Nop record (`log_kernel_event`).
const FLAG_KERNEL_EVENT: u8 = 0xFF;

fn checksum_bytes(parts: &[&[u8]]) -> u32 {
    let mut hash = 0x811C9DC5u32;
    for part in parts {
        for byte in *part {
            hash ^= *byte as u32;
            hash = hash.wrapping_mul(0x01000193);
        }
    }
    hash
}

fn entry_type_from_u8(value: u8) -> Option<JournalEntryType> {
    match value {
        0 => Some(JournalEntryType::Nop),
        1 => Some(JournalEntryType::BeginTx),
        2 => Some(JournalEntryType::CommitTx),
        3 => Some(JournalEntryType::AbortTx),
        4 => Some(JournalEntryType::WriteBlock),
        5 => Some(JournalEntryType::DeleteFile),
        6 => Some(JournalEntryType::CreateFile),
        7 => Some(JournalEntryType::RenameFile),
        _ => None,
    }
}

fn read_u32(buf: &[u8], offset: usize) -> u32 {
    u32::from_le_bytes(buf[offset..offset + 4].try_into().unwrap_or([0; 4]))
}

fn read_u64(buf: &[u8], offset: usize) -> u64 {
    u64::from_le_bytes(buf[offset..offset + 8].try_into().unwrap_or([0; 8]))
}

impl Journal {
    fn new() -> Self {
        Journal {
            enabled: false,
            head: 0,
            tail: 0,
            next_seq: 1,
            next_tx_id: 1,
            current_tx: None,
            tx_buffer: Vec::new(),
            last_committed_seq: 0,
            checkpointed: true,
        }
    }

    // ── Transaction management ────────────────────────────────────────────

    /// Begin a new transaction; returns the transaction ID.
    pub fn begin_tx(&mut self) -> u64 {
        if let Some(tx) = self.current_tx {
            return tx;
        }
        let tx_id = self.next_tx_id;
        self.next_tx_id += 1;
        self.current_tx = Some(tx_id);
        self.push(JournalEntryType::BeginTx, tx_id, 0, Vec::new());
        tx_id
    }

    fn push(&mut self, entry_type: JournalEntryType, tx_id: u64, target_sector: u64, data: Vec<u8>) {
        self.tx_buffer.push(JournalEntry { entry_type, seq: self.next_seq, tx_id, target_sector, data });
        self.next_seq += 1;
    }

    /// Buffer a block write within the current transaction.
    pub fn log_write(&mut self, sector: u64, data: &[u8]) {
        let tx_id = self.begin_tx();
        self.push(JournalEntryType::WriteBlock, tx_id, sector, Vec::from(data));
    }

    /// Log a file creation event.
    pub fn log_create(&mut self, name: &str) {
        let tx_id = self.begin_tx();
        self.push(JournalEntryType::CreateFile, tx_id, 0, Vec::from(name.as_bytes()));
    }

    /// Log a file deletion event.
    pub fn log_delete(&mut self, name: &str) {
        let tx_id = self.begin_tx();
        self.push(JournalEntryType::DeleteFile, tx_id, 0, Vec::from(name.as_bytes()));
    }

    /// Log a rename.
    pub fn log_rename(&mut self, from: &str, to: &str) {
        let tx_id = self.begin_tx();
        let mut payload = Vec::from(from.as_bytes());
        payload.push(0); // null separator
        payload.extend_from_slice(to.as_bytes());
        self.push(JournalEntryType::RenameFile, tx_id, 0, payload);
    }

    /// Log sectors in use (`tail..head`).
    fn used_sectors(&self) -> u64 {
        (self.head as u64 + JOURNAL_LOG_SECTORS - self.tail as u64) % JOURNAL_LOG_SECTORS
    }

    /// Free log sectors (one slot stays empty so `head == tail` means empty).
    fn free_sectors(&self) -> u64 {
        JOURNAL_LOG_SECTORS - 1 - self.used_sectors()
    }

    /// Commit the current transaction: append its records, then persist the
    /// superblock with the new head (the commit point). Does NOT write the
    /// target sectors home — `write_sectors_atomic` does that.
    pub fn commit(&mut self) -> Result<(), &'static str> {
        let tx_id = match self.current_tx.take() {
            Some(id) => id,
            None => return Ok(()), // nothing to commit
        };
        self.push(JournalEntryType::CommitTx, tx_id, 0, Vec::new());
        let entries: Vec<JournalEntry> = self.tx_buffer.drain(..).collect();

        // Reclaim the log if everything before is home; otherwise try to
        // finish the earlier transaction(s) first.
        if !self.checkpointed {
            let _ = self.checkpoint();
        }
        if self.checkpointed {
            self.tail = self.head;
        }
        let needed: u64 = entries.iter().map(|e| entry_sectors(e.entry_type) as u64).sum();
        if needed > self.free_sectors() {
            return Err("journal full");
        }

        let saved_head = self.head;
        for entry in &entries {
            if let Err(e) = self.write_entry_to_disk(entry, 0) {
                self.head = saved_head;
                return Err(e);
            }
        }
        let saved_seq = self.last_committed_seq;
        self.last_committed_seq = self.next_seq - 1;
        if let Err(e) = self.update_superblock() {
            // Not committed: the records past the old head are ignored.
            self.head = saved_head;
            self.last_committed_seq = saved_seq;
            return Err(e);
        }
        self.checkpointed = false;
        Ok(())
    }

    /// Abort the current transaction (discard buffered entries).
    pub fn abort(&mut self) {
        self.current_tx = None;
        self.tx_buffer.clear();
    }

    /// Re-apply every committed transaction still in the log to its home
    /// sectors (after an earlier home write failed). On success the log is
    /// reclaimable.
    fn checkpoint(&mut self) -> Result<(), &'static str> {
        let (_, ok, _, _) = self.replay_log();
        if ok {
            self.checkpointed = true;
            self.tail = self.head;
            let _ = self.update_superblock();
            Ok(())
        } else {
            Err("journal checkpoint failed")
        }
    }

    // ── Disk I/O ──────────────────────────────────────────────────────────

    /// Append one record at `head` (space must have been checked).
    fn write_entry_to_disk(&mut self, entry: &JournalEntry, flags: u8) -> Result<(), &'static str> {
        let is_block = entry.entry_type == JournalEntryType::WriteBlock;
        if is_block && entry.data.len() != SECTOR_SIZE {
            return Err("journal block write must be exactly one sector");
        }
        if !is_block && entry.data.len() > INLINE_PAYLOAD_MAX {
            return Err("journal inline payload too large");
        }

        let header_index = self.head;
        let header_sector = journal_sector(header_index);
        let payload_index = next_index(header_index);

        let mut header = [0u8; SECTOR_SIZE];
        header[ENTRY_TYPE_OFFSET] = entry.entry_type as u8;
        header[FLAGS_OFFSET] = flags;
        header[SEQ_OFFSET..SEQ_OFFSET + 8].copy_from_slice(&entry.seq.to_le_bytes());
        header[TX_OFFSET..TX_OFFSET + 8].copy_from_slice(&entry.tx_id.to_le_bytes());
        header[TARGET_OFFSET..TARGET_OFFSET + 8].copy_from_slice(&entry.target_sector.to_le_bytes());
        header[DATA_LEN_OFFSET..DATA_LEN_OFFSET + 4]
            .copy_from_slice(&(entry.data.len() as u32).to_le_bytes());

        let checksum = if is_block {
            let mut payload = [0u8; SECTOR_SIZE];
            payload.copy_from_slice(&entry.data);
            sys_write_sector(journal_sector(payload_index), &payload)
                .map_err(|_| "journal payload write failed")?;
            checksum_bytes(&[&header[..CHECKSUM_OFFSET], &payload])
        } else {
            if !entry.data.is_empty() {
                header[INLINE_PAYLOAD_OFFSET..INLINE_PAYLOAD_OFFSET + entry.data.len()]
                    .copy_from_slice(&entry.data);
            }
            checksum_bytes(&[
                &header[..CHECKSUM_OFFSET],
                &header[INLINE_PAYLOAD_OFFSET..INLINE_PAYLOAD_OFFSET + entry.data.len()],
            ])
        };
        header[CHECKSUM_OFFSET..CHECKSUM_OFFSET + 4].copy_from_slice(&checksum.to_le_bytes());

        sys_write_sector(header_sector, &header).map_err(|_| "journal header write failed")?;

        // Advance head by whole records only; `tail` is never touched here.
        for _ in 0..entry_sectors(entry.entry_type) {
            self.head = next_index(self.head);
        }
        Ok(())
    }

    fn update_superblock(&self) -> Result<(), &'static str> {
        let mut buf = [0u8; SECTOR_SIZE];
        buf[0..4].copy_from_slice(&JOURNAL_MAGIC.to_le_bytes());
        buf[4..8].copy_from_slice(&JOURNAL_VERSION.to_le_bytes());
        buf[8..12].copy_from_slice(&self.head.to_le_bytes());
        buf[12..16].copy_from_slice(&self.tail.to_le_bytes());
        buf[16..24].copy_from_slice(&self.last_committed_seq.to_le_bytes());
        sys_write_sector(JOURNAL_START, &buf).map_err(|_| "journal superblock write failed")
    }

    // ── Recovery ──────────────────────────────────────────────────────────

    fn reset_log(&mut self) {
        self.head = 0;
        self.tail = 0;
        self.last_committed_seq = 0;
        self.current_tx = None;
        self.tx_buffer.clear();
        self.checkpointed = true;
        let _ = self.update_superblock();
    }

    fn read_entry_at(&self, index: u32) -> Result<(JournalEntry, u32), &'static str> {
        let mut header = [0u8; SECTOR_SIZE];
        sys_read_sector(journal_sector(index), &mut header)
            .map_err(|_| "journal header read failed")?;

        let entry_type = entry_type_from_u8(header[ENTRY_TYPE_OFFSET])
            .ok_or("invalid journal entry type")?;
        let seq = read_u64(&header, SEQ_OFFSET);
        let tx_id = read_u64(&header, TX_OFFSET);
        let target_sector = read_u64(&header, TARGET_OFFSET);
        let data_len = read_u32(&header, DATA_LEN_OFFSET) as usize;
        let stored_checksum = read_u32(&header, CHECKSUM_OFFSET);

        if seq == 0 && entry_type != JournalEntryType::Nop {
            return Err("invalid journal sequence");
        }

        let is_block = entry_type == JournalEntryType::WriteBlock;
        let (data, consumed, actual_checksum) = if is_block {
            if data_len != SECTOR_SIZE {
                return Err("invalid journal block payload length");
            }
            let payload_index = next_index(index);
            let mut payload = [0u8; SECTOR_SIZE];
            sys_read_sector(journal_sector(payload_index), &mut payload)
                .map_err(|_| "journal payload read failed")?;
            (
                Vec::from(&payload[..]),
                2,
                checksum_bytes(&[&header[..CHECKSUM_OFFSET], &payload]),
            )
        } else {
            if data_len > INLINE_PAYLOAD_MAX {
                return Err("invalid journal inline payload length");
            }
            let payload = &header[INLINE_PAYLOAD_OFFSET..INLINE_PAYLOAD_OFFSET + data_len];
            (
                Vec::from(payload),
                1,
                checksum_bytes(&[&header[..CHECKSUM_OFFSET], payload]),
            )
        };

        if stored_checksum != actual_checksum {
            return Err("journal checksum mismatch");
        }

        Ok((JournalEntry { entry_type, seq, tx_id, target_sector, data }, consumed))
    }

    /// Scan `tail..head` and write every committed transaction's blocks home.
    /// Returns (blocks replayed, all home writes OK, max seq, max tx id).
    /// A corrupt record ends the scan: everything before it was replayed,
    /// nothing after it can be trusted (record boundaries are lost).
    fn replay_log(&mut self) -> (u32, bool, u64, u64) {
        let mut replayed = 0u32;
        let mut all_ok = true;
        let mut cur = self.tail;
        let mut scanned = 0u64;
        let mut pending_tx: Option<u64> = None;
        let mut pending_writes: Vec<JournalEntry> = Vec::new();
        let mut max_seq = self.last_committed_seq;
        let mut max_tx = 0u64;

        while cur != self.head && scanned < JOURNAL_LOG_SECTORS {
            let (entry, consumed) = match self.read_entry_at(cur) {
                Ok(v) => v,
                Err(e) => {
                    crate::serial_println!("[journal] Corrupt entry at {}: {} (stopping replay)", cur, e);
                    break;
                }
            };

            max_seq = core::cmp::max(max_seq, entry.seq);
            max_tx = core::cmp::max(max_tx, entry.tx_id);

            match entry.entry_type {
                JournalEntryType::BeginTx => {
                    pending_tx = Some(entry.tx_id);
                    pending_writes.clear();
                }
                JournalEntryType::WriteBlock => {
                    if pending_tx == Some(entry.tx_id) {
                        pending_writes.push(entry);
                    }
                }
                JournalEntryType::CommitTx => {
                    if pending_tx == Some(entry.tx_id) {
                        for write in &pending_writes {
                            if write.target_sector > 0 && write.data.len() == SECTOR_SIZE {
                                let mut replay_buf = [0u8; SECTOR_SIZE];
                                replay_buf.copy_from_slice(&write.data);
                                if sys_write_sector(write.target_sector, &replay_buf).is_ok() {
                                    replayed += 1;
                                } else {
                                    all_ok = false;
                                }
                            }
                        }
                        self.last_committed_seq = entry.seq;
                    }
                    pending_tx = None;
                    pending_writes.clear();
                }
                JournalEntryType::AbortTx => {
                    pending_tx = None;
                    pending_writes.clear();
                }
                _ => {}
            }

            for _ in 0..consumed {
                cur = next_index(cur);
                scanned += 1;
            }
        }
        (replayed, all_ok, max_seq, max_tx)
    }

    /// Read journal superblock and entries; replay committed transactions.
    pub fn recover(&mut self) -> u32 {
        let mut sb_buf = [0u8; SECTOR_SIZE];
        if sys_read_sector(JOURNAL_START, &mut sb_buf).is_err() {
            return 0;
        }
        let magic = u32::from_le_bytes(sb_buf[0..4].try_into().unwrap_or([0;4]));
        if magic != JOURNAL_MAGIC {
            crate::serial_println!("[journal] No journal found, starting fresh");
            self.enabled = true;
            let _ = self.update_superblock();
            return 0;
        }

        let version = u32::from_le_bytes(sb_buf[4..8].try_into().unwrap_or([0;4]));
        self.head = u32::from_le_bytes(sb_buf[8..12].try_into().unwrap_or([0;4]));
        self.tail = u32::from_le_bytes(sb_buf[12..16].try_into().unwrap_or([0;4]));
        self.last_committed_seq = u64::from_le_bytes(sb_buf[16..24].try_into().unwrap_or([0;8]));
        if version != JOURNAL_VERSION
            || self.head as u64 >= JOURNAL_LOG_SECTORS
            || self.tail as u64 >= JOURNAL_LOG_SECTORS
        {
            crate::serial_println!("[journal] Invalid journal metadata, resetting log");
            self.reset_log();
            self.enabled = true;
            return 0;
        }

        let (replayed, ok, max_seq, max_tx) = self.replay_log();
        if !ok {
            crate::serial_println!("[journal] WARNING: some replayed blocks could not be written");
        }
        self.tail = self.head;
        self.checkpointed = true;
        self.next_seq = max_seq.saturating_add(1);
        self.next_tx_id = max_tx.saturating_add(1).max(1);
        let _ = self.update_superblock();

        crate::serial_println!("[journal] Recovery complete: {} block(s) replayed", replayed);
        self.enabled = true;
        replayed
    }
}

// ── Global journal instance ───────────────────────────────────────────────

lazy_static! {
    pub static ref JOURNAL: Mutex<Journal> = Mutex::new(Journal::new());
}

// ── Convenience functions ─────────────────────────────────────────────────

pub fn init() {
    let replayed = JOURNAL.lock().recover();
    if replayed > 0 {
        crate::serial_println!("[journal] Crash recovery: {} sector(s) restored", replayed);
    } else {
        crate::serial_println!("[journal] Journaling active");
    }
}

pub fn is_enabled() -> bool {
    JOURNAL.lock().enabled
}

/// Record a kernel event (OOM, driver error, ...) in the log as a proper
/// checksummed Nop record (flags = 0xFF) so it is visible to anyone dumping
/// the journal, without disturbing recovery: Nop records are skipped by
/// replay, the record gets a real sequence number, and `head` is persisted.
/// Never blocks (try_lock) and never writes while a transaction is being
/// built or when the log has no room; it is always echoed to serial.
pub fn log_kernel_event(message: &str) {
    crate::serial_println!("[journal] kernel event: {}", message);
    let Some(mut j) = JOURNAL.try_lock() else { return };
    if !j.enabled || j.current_tx.is_some() {
        return;
    }
    if j.checkpointed {
        j.tail = j.head;
    }
    if j.free_sectors() < 1 {
        return;
    }
    let bytes = message.as_bytes();
    let n = bytes.len().min(INLINE_PAYLOAD_MAX);
    let entry = JournalEntry {
        entry_type: JournalEntryType::Nop,
        seq: j.next_seq,
        tx_id: 0,
        target_sector: 0,
        data: Vec::from(&bytes[..n]),
    };
    let saved_head = j.head;
    if j.write_entry_to_disk(&entry, FLAG_KERNEL_EVENT).is_ok() && j.update_superblock().is_ok() {
        j.next_seq += 1;
    } else {
        j.head = saved_head;
    }
}

/// Atomically apply a set of sector writes: one journal transaction holding
/// every block, committed with a single superblock update, then each block
/// is written home. Returns Ok once the transaction is durable in the log
/// (a failed home write is retried by the next commit and replayed at boot),
/// Err if it could not be committed (nothing changed on disk).
pub fn write_sectors_atomic(writes: &[(u64, [u8; SECTOR_SIZE])]) -> Result<(), &'static str> {
    let mut journal = JOURNAL.lock();
    if !journal.enabled {
        drop(journal);
        for (sector, data) in writes {
            sys_write_sector(*sector, data).map_err(|_| "target sector write failed")?;
        }
        return Ok(());
    }
    journal.abort(); // never mix with a stray half-built transaction
    journal.begin_tx();
    for (sector, data) in writes {
        journal.log_write(*sector, data);
    }
    if let Err(e) = journal.commit() {
        journal.abort();
        return Err(e);
    }
    // Home writes happen under the journal lock so no later commit can
    // reclaim the log before this transaction is checkpointed.
    let mut home_ok = true;
    for (sector, data) in writes {
        if sys_write_sector(*sector, data).is_err() {
            home_ok = false;
        }
    }
    if home_ok {
        journal.checkpointed = true;
    } else {
        crate::serial_println!("[journal] WARNING: home write failed; transaction kept in the log");
    }
    Ok(())
}

/// Write a single sector through the journal (see `write_sectors_atomic`).
pub fn write_sector_atomic(sector: u64, data: &[u8; SECTOR_SIZE]) -> Result<(), &'static str> {
    write_sectors_atomic(&[(sector, *data)])
}
