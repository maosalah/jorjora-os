//! R3-P0 — service-name registry (kill hardcoded ACLs, step 1).
//!
//! A Ring-3 service registers itself under a well-known name (`fsd` → "fs",
//! `netd` → "net", the compositor → "display", …); clients **look services up by
//! name** instead of hardcoding pids. This is the *discovery* layer of the R3
//! capability-handle model: once a client can resolve a service by name, IPC/SHM
//! ACLs can be migrated off hardcoded "the display server" pids and onto
//! registry-resolved endpoints (R3-P2), and the name can later resolve to an
//! unforgeable handle rather than a raw pid (R3-P1).
//!
//! Stale entries are reaped when their owner dies (`release_process`), so a lookup
//! only ever returns a live owner. The registry is *discovery only* — it grants no
//! authority; the existing capability/ACL checks still gate the actual IPC.

use alloc::string::String;
use alloc::vec::Vec;
use spin::Mutex;

use crate::kernel::scheduler::ProcessId;

/// Cap the table so a misbehaving process can't exhaust kernel memory by registering
/// unbounded names.
const MAX_SERVICES: usize = 64;
/// Longest service name accepted.
pub const MAX_NAME_LEN: usize = 64;
/// Names one process may hold. Without a per-owner quota a single app could
/// fill the table, and a restarting compositor/fsd/netd could then no longer
/// publish its well-known name.
const MAX_PER_OWNER: usize = 4;

struct Service {
    name: String,
    owner: ProcessId,
}

static REGISTRY: Mutex<Vec<Service>> = Mutex::new(Vec::new());

/// Register `pid` under `name`. Idempotent for the same owner; errors if a (live)
/// process already holds the name, or if the table (or the owner's quota) is
/// full. `reserved` names (already authorized by the caller) bypass the global
/// cap, so ordinary registrations can never lock a system service out.
pub fn register(pid: ProcessId, name: &str, reserved: bool) -> Result<(), &'static str> {
    if name.is_empty() || name.len() > MAX_NAME_LEN {
        return Err("bad name");
    }
    let mut reg = REGISTRY.lock();
    if let Some(e) = reg.iter_mut().find(|e| e.name == name) {
        if e.owner == pid {
            return Ok(()); // idempotent re-register by the same owner
        }
        return Err("name taken"); // a dead owner's entry was already reaped on exit
    }
    if !reserved
        && (reg.len() >= MAX_SERVICES || reg.iter().filter(|e| e.owner == pid).count() >= MAX_PER_OWNER)
    {
        return Err("registry full");
    }
    reg.push(Service { name: String::from(name), owner: pid });
    Ok(())
}

/// Resolve `name` to its owning pid, if registered.
pub fn lookup(name: &str) -> Option<ProcessId> {
    let reg = REGISTRY.lock();
    reg.iter().find(|e| e.name == name).map(|e| e.owner)
}

/// Drop every registration owned by a (dying) process, so its names free up.
pub fn release_process(pid: ProcessId) {
    REGISTRY.lock().retain(|e| e.owner != pid);
}

/// Number of registered services (diagnostics).
pub fn count() -> usize {
    REGISTRY.lock().len()
}
