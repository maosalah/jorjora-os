//! R3-P1 — per-process **handle table** of unforgeable object references.
//!
//! A handle is a small per-process integer the *kernel* issues; a process cannot
//! fabricate one for an object it was never given. Handles reference kernel objects:
//!   - `Endpoint(pid)` — a send-right to a process's mailbox (a server endpoint).
//!   - `ShmSeg(id)`    — a right to attach a shared-memory segment.
//!
//! Handles are obtained only by (a) resolving a name in the service registry
//! (`svc_lookup_h` → an `Endpoint` to the owner), (b) being *granted* one by a holder
//! (handle transfer), or (c) deriving one for an object you own (`handle_for_shm`).
//! Holding a handle is itself the authority to use the object (capability model), so
//! the IPC/SHM ACLs (R3-P2) can authorize on "does the caller hold a handle?" instead
//! of hardcoded "is the caller the display server?" role checks.

use alloc::collections::BTreeMap;
use alloc::vec::Vec;
use spin::Mutex;

use crate::kernel::scheduler::ProcessId;

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum HandleObject {
    /// Send-right to `pid`'s mailbox.
    Endpoint(ProcessId),
    /// Attach-right to SHM segment `id`.
    ShmSeg(u32),
}

/// Cap per-process handles so a process can't exhaust kernel memory.
const MAX_HANDLES_PER_PROC: usize = 256;

/// B-7: at most this many slots of a target's table may hold handles *granted* by
/// other processes, so granters can never fill a service's table and starve its
/// own `svc_lookup_h`/`handle_for_shm` installs.
pub const MAX_GRANTED_PER_TARGET: usize = 64;
/// …and at most this many of those may come from any ONE granter, so a single
/// process can't monopolise a target's grant budget either.
pub const MAX_GRANTED_PER_GRANTER: usize = 16;

struct Table {
    /// Handle id `h` maps to `slots[h - 1]` (id 0 is reserved as "invalid").
    slots: Vec<Option<HandleObject>>,
    /// Parallel to `slots`: the pid that granted the handle in that slot (0 for a
    /// handle the owner acquired itself). Drives the B-7 grant quotas.
    granted_by: Vec<ProcessId>,
}

impl Table {
    fn new() -> Self {
        Table { slots: Vec::new(), granted_by: Vec::new() }
    }

    fn install(&mut self, obj: HandleObject, granter: ProcessId) -> Option<u64> {
        if let Some(i) = self.slots.iter().position(|s| s.is_none()) {
            self.slots[i] = Some(obj);
            self.granted_by[i] = granter;
            return Some(i as u64 + 1);
        }
        if self.slots.len() >= MAX_HANDLES_PER_PROC {
            return None;
        }
        self.slots.push(Some(obj));
        self.granted_by.push(granter);
        Some(self.slots.len() as u64)
    }

    /// Live granted handles in this table: `(total, from granter)`.
    fn granted_counts(&self, granter: ProcessId) -> (usize, usize) {
        let mut total = 0;
        let mut mine = 0;
        for (slot, &g) in self.slots.iter().zip(self.granted_by.iter()) {
            if slot.is_some() && g != 0 {
                total += 1;
                if g == granter {
                    mine += 1;
                }
            }
        }
        (total, mine)
    }
    fn get(&self, h: u64) -> Option<HandleObject> {
        if h == 0 {
            return None;
        }
        self.slots.get((h - 1) as usize).copied().flatten()
    }
}

static HANDLES: Mutex<BTreeMap<ProcessId, Table>> = Mutex::new(BTreeMap::new());

/// Install `obj` in `pid`'s table; returns a handle id (≥1) or 0 if the table is full.
pub fn install(pid: ProcessId, obj: HandleObject) -> u64 {
    let mut all = HANDLES.lock();
    let t = all.entry(pid).or_insert_with(Table::new);
    t.install(obj, 0).unwrap_or(0)
}

/// Why a grant into another process's table was refused.
pub enum GrantError {
    /// The target's table (or its grant budget) is full.
    TableFull,
    /// The granter already has `MAX_GRANTED_PER_GRANTER` live grants in the target.
    GranterQuota,
}

/// Install `obj` into `target`'s table on behalf of `granter` (handle transfer),
/// enforcing the per-target and per-granter grant quotas (B-7). Returns the new
/// handle id in `target`'s table.
pub fn install_granted(target: ProcessId, granter: ProcessId, obj: HandleObject) -> Result<u64, GrantError> {
    let mut all = HANDLES.lock();
    let t = all.entry(target).or_insert_with(Table::new);
    // A granter of 0 would be indistinguishable from a self-acquired handle.
    let granter = if granter == 0 { ProcessId::MAX } else { granter };
    let (total, mine) = t.granted_counts(granter);
    if mine >= MAX_GRANTED_PER_GRANTER {
        return Err(GrantError::GranterQuota);
    }
    if total >= MAX_GRANTED_PER_TARGET {
        return Err(GrantError::TableFull);
    }
    t.install(obj, granter).ok_or(GrantError::TableFull)
}

/// Resolve handle `h` held by `pid` to its object.
pub fn resolve(pid: ProcessId, h: u64) -> Option<HandleObject> {
    HANDLES.lock().get(&pid)?.get(h)
}

/// True iff `pid` holds an `Endpoint` handle to `target`.
pub fn holds_endpoint(pid: ProcessId, target: ProcessId) -> bool {
    HANDLES
        .lock()
        .get(&pid)
        .map_or(false, |t| t.slots.iter().flatten().any(|o| *o == HandleObject::Endpoint(target)))
}

/// True iff `pid` holds a `ShmSeg` handle to segment `id`.
pub fn holds_shm(pid: ProcessId, id: u32) -> bool {
    HANDLES
        .lock()
        .get(&pid)
        .map_or(false, |t| t.slots.iter().flatten().any(|o| *o == HandleObject::ShmSeg(id)))
}

/// Close handle `h` for `pid`. Returns true if it was live.
pub fn close(pid: ProcessId, h: u64) -> bool {
    let mut all = HANDLES.lock();
    if let Some(t) = all.get_mut(&pid) {
        if h != 0 {
            if let Some(slot) = t.slots.get_mut((h - 1) as usize) {
                return slot.take().is_some();
            }
        }
    }
    false
}

/// Drop a (dying) process's whole handle table.
pub fn release_process(pid: ProcessId) {
    HANDLES.lock().remove(&pid);
}

#[cfg(feature = "test_mode")]
pub static TESTS: &[(&str, fn())] = &[("handle_table", test_handle_table)];

#[cfg(feature = "test_mode")]
fn test_handle_table() {
    // Use a synthetic pid that no real process will hold.
    let p: ProcessId = 0xFFFF_FFF0;
    let h_ep = install(p, HandleObject::Endpoint(42));
    let h_shm = install(p, HandleObject::ShmSeg(7));
    assert!(h_ep >= 1 && h_shm >= 1 && h_ep != h_shm, "handles allocate distinct ids");
    assert!(resolve(p, h_ep) == Some(HandleObject::Endpoint(42)), "endpoint resolves");
    assert!(resolve(p, h_shm) == Some(HandleObject::ShmSeg(7)), "shm resolves");
    assert!(resolve(p, 0).is_none(), "handle 0 is invalid");
    assert!(holds_endpoint(p, 42) && !holds_endpoint(p, 43), "holds_endpoint discriminates");
    assert!(holds_shm(p, 7) && !holds_shm(p, 8), "holds_shm discriminates");
    assert!(close(p, h_ep) && !close(p, h_ep), "close is one-shot");
    assert!(!holds_endpoint(p, 42), "closed endpoint no longer held");
    release_process(p);
    assert!(resolve(p, h_shm).is_none(), "release drops the table");
}
