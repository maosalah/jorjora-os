//! Per-address-space memory accounting and limits.
//!
//! Every user address space (keyed by its PML4 physical address — the value the
//! page-fault path has without consulting the process table) carries:
//!  - `rss`: resident private leaf pages, the same quantity `count_user_frames`
//!    walks for (image / heap / stack / mmap / page-cache pages mapped in;
//!    SHM / framebuffer / vDSO excluded). Seeded lazily by one page-table walk
//!    the first time the space is charged, then maintained incrementally on
//!    every map (demand-zero, VMA fill, file fault, swap-in) and unmap
//!    (munmap reclaim, swap-out). COW breaks do not change it (one leaf before,
//!    one leaf after).
//!  - `swapped`: pages currently held compressed in zram.
//!  - limits: `RLIMIT_RSS` (enforced at fault time — a fault that would exceed it
//!    kills the process with ENOMEM) and `RLIMIT_AS` (enforced by mmap/brk
//!    against the VMA list). A sandbox's `max_memory` caps both.
//!
//! Lock order: this table's lock is a LEAF — it is taken while the frame
//! allocator (address-space) lock may be held, and never takes another lock.

use alloc::collections::BTreeMap;
use spin::Mutex;

/// Linux-compatible resource numbers accepted by `setrlimit`/`getrlimit`.
pub const RLIMIT_RSS: u64 = 5;
pub const RLIMIT_AS: u64 = 9;
pub const RLIM_INFINITY: u64 = u64::MAX;

#[derive(Debug, Clone, Copy)]
pub struct Entry {
    /// Resident pages (valid once `seeded`).
    pub rss: u64,
    pub peak: u64,
    pub seeded: bool,
    /// Pages currently compressed in zram.
    pub swapped: u64,
    /// Page faults serviced (demand-zero / file / COW / swap-in).
    pub faults: u64,
    /// Explicit rlimits (bytes; RLIM_INFINITY = none).
    pub limit_rss: u64,
    pub limit_as: u64,
    /// Sandbox `max_memory` (bytes; refreshed periodically by `prepare`).
    pub sandbox_limit: u64,
    /// Tick of the last limit refresh (0 = never).
    pub refreshed_at: u64,
}

impl Entry {
    const fn new() -> Self {
        Entry {
            rss: 0,
            peak: 0,
            seeded: false,
            swapped: 0,
            faults: 0,
            limit_rss: RLIM_INFINITY,
            limit_as: RLIM_INFINITY,
            sandbox_limit: RLIM_INFINITY,
            refreshed_at: 0,
        }
    }

    /// Effective resident-set ceiling in pages.
    pub fn rss_limit_pages(&self) -> u64 {
        let bytes = self.limit_rss.min(self.sandbox_limit);
        if bytes == RLIM_INFINITY {
            u64::MAX
        } else {
            bytes / 4096
        }
    }

    /// Effective virtual-size ceiling in bytes.
    pub fn as_limit_bytes(&self) -> u64 {
        self.limit_as.min(self.sandbox_limit)
    }
}

static ACCT: Mutex<BTreeMap<u64, Entry>> = Mutex::new(BTreeMap::new());

/// Refresh interval for the sandbox-limit lookup (ticks, 100 Hz).
const REFRESH_TICKS: u64 = 100;

/// Make sure the entry for `pml4` exists and its limits are current. Called from
/// the user page-fault path and the mem syscalls WITHOUT the frame-allocator lock
/// held (it consults the process table and the sandbox). On first sight of an
/// address space the parent's explicit rlimits are inherited (fork / spawn).
pub fn prepare(pml4: u64) {
    let now = crate::kernel::interrupts::get_ticks();
    {
        let t = ACCT.lock();
        if let Some(e) = t.get(&pml4) {
            if e.refreshed_at != 0 && now.saturating_sub(e.refreshed_at) < REFRESH_TICKS {
                return;
            }
        }
    }
    // Resolve pid / parent without holding ACCT (process-table lock first).
    let (pid, parent_pml4) = {
        let Some(pm) = crate::kernel::process::PROCESS_MANAGER.try_lock() else { return };
        let Some(pid) = pm.pid_for_page_table(pml4) else { return };
        let parent = pm
            .get_process(pid)
            .and_then(|p| p.parent_pid)
            .and_then(|pp| pm.page_table_phys_of(pp))
            .filter(|&p| p != 0 && p != pml4);
        (pid, parent)
    };
    let sandbox = crate::kernel::sandbox::max_memory(pid);
    let mut t = ACCT.lock();
    let inherited = parent_pml4.and_then(|p| t.get(&p).map(|e| (e.limit_rss, e.limit_as)));
    let fresh = !t.contains_key(&pml4);
    let e = t.entry(pml4).or_insert_with(Entry::new);
    if fresh {
        if let Some((r, a)) = inherited {
            e.limit_rss = r;
            e.limit_as = a;
        }
    }
    e.sandbox_limit = sandbox;
    e.refreshed_at = now.max(1);
}

/// Charge one newly-resident page to `pml4`. `seed` counts the CURRENT resident
/// pages (one page-table walk) the first time. Returns false — and charges
/// nothing — if the page would exceed the RSS limit. `force` skips the limit
/// (swap-in of a page the process already owned).
/// Caller holds the frame-allocator lock (so the seed walk is coherent).
pub fn charge(pml4: u64, force: bool, seed: impl FnOnce() -> u64) -> bool {
    let mut t = ACCT.lock();
    let e = t.entry(pml4).or_insert_with(Entry::new);
    if !e.seeded {
        e.rss = seed();
        e.seeded = true;
    }
    if !force && e.rss.saturating_add(1) > e.rss_limit_pages() {
        return false;
    }
    e.rss += 1;
    e.faults += 1;
    if e.rss > e.peak {
        e.peak = e.rss;
    }
    true
}

/// A page the process already owned became resident again (swap-in / aborted
/// swap-out): no limit check; only adjusts a seeded count (an unseeded one will
/// count the page when it is seeded).
pub fn add_resident(pml4: u64, n: u64) {
    let mut t = ACCT.lock();
    let e = t.entry(pml4).or_insert_with(Entry::new);
    e.faults += 1;
    if e.seeded {
        e.rss += n;
        if e.rss > e.peak {
            e.peak = e.rss;
        }
    }
}

/// Record a freshly walked resident count if the entry is not seeded yet.
/// Caller holds the frame-allocator lock (so the walk was coherent).
pub fn seed(pml4: u64, rss: u64) {
    let mut t = ACCT.lock();
    let e = t.entry(pml4).or_insert_with(Entry::new);
    if !e.seeded {
        e.rss = rss;
        e.seeded = true;
        e.peak = e.peak.max(rss);
    }
}

/// Count a fault that did not change residency (COW break).
pub fn note_fault(pml4: u64) {
    if let Some(e) = ACCT.lock().get_mut(&pml4) {
        e.faults += 1;
    }
}

/// Un-charge `n` pages that stopped being resident (munmap, swap-out).
pub fn uncharge(pml4: u64, n: u64) {
    if n == 0 {
        return;
    }
    if let Some(e) = ACCT.lock().get_mut(&pml4) {
        if e.seeded {
            e.rss = e.rss.saturating_sub(n);
        }
    }
}

/// Adjust the zram-held page count (+1 swap-out, -1 swap-in / slot drop).
pub fn swapped_delta(pml4: u64, delta: i64) {
    let mut t = ACCT.lock();
    let e = t.entry(pml4).or_insert_with(Entry::new);
    if delta >= 0 {
        e.swapped += delta as u64;
    } else {
        e.swapped = e.swapped.saturating_sub(delta.unsigned_abs());
    }
}

/// Drop the entry of a torn-down address space (its PML4 frame may be reused).
pub fn forget(pml4: u64) {
    ACCT.lock().remove(&pml4);
}

/// Snapshot of an address space's entry (None if never seen).
pub fn get(pml4: u64) -> Option<Entry> {
    ACCT.lock().get(&pml4).copied()
}

/// Seeded RSS if known (no walk).
pub fn rss_if_known(pml4: u64) -> Option<u64> {
    ACCT.lock().get(&pml4).filter(|e| e.seeded).map(|e| e.rss)
}

/// Set an explicit limit. Returns false for an unknown resource.
pub fn set_limit(pml4: u64, resource: u64, value: u64) -> bool {
    let mut t = ACCT.lock();
    let e = t.entry(pml4).or_insert_with(Entry::new);
    match resource {
        RLIMIT_RSS => e.limit_rss = value,
        RLIMIT_AS => e.limit_as = value,
        _ => return false,
    }
    true
}

/// Read an explicit limit (not the sandbox cap). None for an unknown resource.
pub fn get_limit(pml4: u64, resource: u64) -> Option<u64> {
    let t = ACCT.lock();
    let e = t.get(&pml4).copied().unwrap_or(Entry::new());
    match resource {
        RLIMIT_RSS => Some(e.limit_rss),
        RLIMIT_AS => Some(e.limit_as),
        _ => None,
    }
}
