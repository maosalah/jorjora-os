//! File Locking (flock / POSIX advisory locks)
//!
//! Implements:
//!  - BSD flock-style whole-file locks (LOCK_SH / LOCK_EX / LOCK_UN)
//!  - POSIX byte-range advisory locks (fcntl F_SETLK / F_GETLK)
//!
//! Locks are advisory: cooperating processes respect them; the kernel
//! does not prevent raw I/O from bypassing them.

use alloc::string::String;
use alloc::vec::Vec;
use alloc::collections::BTreeMap;
use spin::Mutex;
use lazy_static::lazy_static;

use crate::kernel::scheduler::ProcessId;

// ============================================================
// Lock types
// ============================================================

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LockType {
    Shared,    // LOCK_SH / F_RDLCK
    Exclusive, // LOCK_EX / F_WRLCK
    Unlock,    // LOCK_UN / F_UNLCK
}

// ============================================================
// POSIX byte-range lock
// ============================================================

#[derive(Debug, Clone)]
pub struct ByteRangeLock {
    pub pid:    ProcessId,
    pub lock_type: LockType,
    /// First byte of the locked range
    pub start:  u64,
    /// Length in bytes (0 = to end-of-file)
    pub length: u64,
}

impl ByteRangeLock {
    fn end(&self) -> u64 {
        if self.length == 0 { u64::MAX } else { self.start + self.length }
    }

    fn overlaps(&self, other: &ByteRangeLock) -> bool {
        self.start < other.end() && other.start < self.end()
    }
}

// ============================================================
// File lock state
// ============================================================

#[derive(Debug, Clone)]
pub struct FileLockState {
    /// Whole-file flock held by PID (None if unlocked)
    pub flock_holder: Option<(ProcessId, LockType)>,
    /// Number of shared flock holders
    pub flock_shared_count: u32,
    /// POSIX byte-range locks
    pub byte_locks: Vec<ByteRangeLock>,
}

impl FileLockState {
    fn new() -> Self {
        FileLockState {
            flock_holder: None,
            flock_shared_count: 0,
            byte_locks: Vec::new(),
        }
    }

    // ── flock ─────────────────────────────────────────────────────────────

    pub fn flock_acquire(&mut self, pid: ProcessId, lock_type: LockType) -> Result<(), &'static str> {
        match lock_type {
            LockType::Unlock => {
                self.flock_release(pid);
                return Ok(());
            }
            LockType::Shared => {
                // Shared lock: allowed unless there is an exclusive holder
                if let Some((holder, LockType::Exclusive)) = self.flock_holder {
                    if holder != pid {
                        return Err("file locked exclusively by another process");
                    }
                }
                self.flock_shared_count += 1;
                self.flock_holder = Some((pid, LockType::Shared));
                Ok(())
            }
            LockType::Exclusive => {
                // Exclusive: only if no other holder
                if let Some((holder, _)) = self.flock_holder {
                    if holder != pid {
                        return Err("file is locked by another process");
                    }
                }
                if self.flock_shared_count > 1 {
                    return Err("file has shared lock holders");
                }
                self.flock_holder = Some((pid, LockType::Exclusive));
                self.flock_shared_count = 0;
                Ok(())
            }
        }
    }

    pub fn flock_release(&mut self, pid: ProcessId) {
        if let Some((holder, lt)) = self.flock_holder {
            if holder == pid {
                if lt == LockType::Shared && self.flock_shared_count > 0 {
                    self.flock_shared_count -= 1;
                }
                if self.flock_shared_count == 0 {
                    self.flock_holder = None;
                }
            }
        }
    }

    // ── POSIX byte-range ───────────────────────────────────────────────────

    pub fn setlock(&mut self, lock: ByteRangeLock) -> Result<(), &'static str> {
        if lock.lock_type == LockType::Unlock {
            self.byte_locks.retain(|l| !(l.pid == lock.pid && l.overlaps(&lock)));
            return Ok(());
        }

        // Check for conflicting locks from other processes
        for existing in &self.byte_locks {
            if existing.pid != lock.pid && existing.overlaps(&lock) {
                let conflict = match (existing.lock_type, lock.lock_type) {
                    (LockType::Exclusive, _) | (_, LockType::Exclusive) => true,
                    _ => false, // shared+shared is OK
                };
                if conflict {
                    return Err("byte-range lock conflict");
                }
            }
        }

        // Remove any overlapping locks from same PID, then add new
        self.byte_locks.retain(|l| !(l.pid == lock.pid && l.overlaps(&lock)));
        self.byte_locks.push(lock);
        Ok(())
    }

    pub fn getlock(&self, query: &ByteRangeLock) -> Option<&ByteRangeLock> {
        self.byte_locks.iter().find(|l| l.pid != query.pid && l.overlaps(query))
    }

    /// Release all locks held by a process (called on process exit)
    pub fn release_all(&mut self, pid: ProcessId) {
        self.flock_release(pid);
        self.byte_locks.retain(|l| l.pid != pid);
    }
}

// ============================================================
// Global lock table (path → FileLockState)
// ============================================================

lazy_static! {
    static ref LOCK_TABLE: Mutex<BTreeMap<String, FileLockState>> =
        Mutex::new(BTreeMap::new());
}

// ============================================================
// Public API
// ============================================================

/// Acquire or release a whole-file flock.
pub fn flock(path: &str, pid: ProcessId, lock_type: LockType) -> Result<(), &'static str> {
    let mut table = LOCK_TABLE.lock();
    table.entry(String::from(path))
        .or_insert_with(FileLockState::new)
        .flock_acquire(pid, lock_type)
}

/// Set a POSIX byte-range lock.
pub fn setlock(path: &str, lock: ByteRangeLock) -> Result<(), &'static str> {
    let mut table = LOCK_TABLE.lock();
    table.entry(String::from(path))
        .or_insert_with(FileLockState::new)
        .setlock(lock)
}

/// Query a conflicting byte-range lock.  Returns Some if there is a conflict.
pub fn getlock(path: &str, query: ByteRangeLock) -> Option<ByteRangeLock> {
    let table = LOCK_TABLE.lock();
    table.get(path)?.getlock(&query).cloned()
}

/// Release all locks held by `pid` on `path`.
pub fn release_for_pid_path(path: &str, pid: ProcessId) {
    let mut table = LOCK_TABLE.lock();
    if let Some(state) = table.get_mut(path) {
        state.release_all(pid);
    }
}

/// Release all locks held by `pid` across all files (on process exit).
pub fn release_all_for_pid(pid: ProcessId) {
    let mut table = LOCK_TABLE.lock();
    for state in table.values_mut() {
        state.release_all(pid);
    }
}

/// List all locked files (for diagnostic / lsof)
pub fn list_locks() -> Vec<(String, FileLockState)> {
    let table = LOCK_TABLE.lock();
    table.iter()
        .filter(|(_, s)| s.flock_holder.is_some() || !s.byte_locks.is_empty())
        .map(|(k, v)| (k.clone(), v.clone()))
        .collect()
}
