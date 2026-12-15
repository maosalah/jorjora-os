//! Kernel shared-memory registry.
//!
//! Anonymous RAM segments that can be mapped into several processes' address
//! spaces at once, so they share one buffer. This backs the GUI window-server
//! protocol: a client process `create`s a segment for its window's pixels,
//! `attach`es it (gets a VA), and sends the segment id to the compositor, which
//! `attach`es the *same* id (gets its own VA into the same physical frames) and
//! composites the pixels — no per-frame copy across the process boundary.
//!
//! A segment's frames are returned to the allocator only once it is fully dead:
//! no live attachment (`refcount == 0`) AND its owner process has exited
//! (`owner_dead`). The owner holds an implicit reference from `create` until exit,
//! so a segment is never reclaimed while a live process could still map/use it.
//! Segment ids are global and start at 1.

use alloc::vec::Vec;
use lazy_static::lazy_static;
use spin::Mutex;
use x86_64::{structures::paging::PhysFrame, PhysAddr};

use crate::kernel::memory;
use crate::kernel::process::ProcessId;

/// User VA window for SHM attachments — disjoint from the framebuffer window
/// (`0x6000…`), the mmap area (`0x7F00…`) and the stack (`0x7FFF…`).
const SHM_USER_BASE: u64 = 0x0000_6800_0000_0000;
/// VA stride between attachment slots (16 MiB) — bounds the largest segment.
const SHM_STRIDE: u64 = 0x0100_0000;
/// Number of attachment slots in the SHM window. The window must stay inside
/// `memory`'s `SHARED_LO..SHARED_HI` (0x6000…–0x7000…), which teardown/munmap
/// treat as non-private and never free — a slot past it would let process exit
/// free frames another process still maps.
const SHM_SLOTS: u64 = (0x0000_7000_0000_0000 - SHM_USER_BASE) / SHM_STRIDE;
/// Per-segment page cap (8 MiB) — a 1024×768×4 surface is 3 MiB, so this is room.
/// 16 MiB — one full-screen ARGB surface up to 2560x1600 (and exactly one
/// `SHM_STRIDE` slot). 8 MiB failed at 1920x1200, so the login greeter
/// couldn't create its window and exited (no way to log in).
const MAX_SEG_PAGES: usize = 4096;
/// Per-process quotas (2.7): total SHM a single process may own at once, and how
/// many distinct segments — so one process can't exhaust kernel RAM with SHM.
const MAX_SHM_PER_PROCESS: usize = 64 * 1024 * 1024;
const MAX_SHM_SEGMENTS_PER_PROCESS: usize = 64;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ShmError {
    TooLarge,
    NotFound,
    OutOfMemory,
    MapFailed,
    /// Per-process SHM quota exceeded (segment count or total bytes).
    Quota,
    /// The caller has no free attachment slot left in its SHM VA window.
    NoSlot,
}

struct Attachment {
    pid: ProcessId,
    va: u64,
    pages: usize,
}

struct Segment {
    id: u64,
    /// The process that created the segment — the only one (besides the display
    /// server broker) allowed to attach it (2.6 ACL).
    owner: ProcessId,
    /// The owner process has exited. A segment is freed only once BOTH this is
    /// true AND `refcount == 0` (no live attachment). Without this, a segment sits
    /// at `refcount 0` between its owner's `shm_create` and `shm_attach` (two
    /// separate syscalls) — and any *unrelated* process exiting in that window
    /// would `release_process`-free it out from under the still-live owner, whose
    /// `shm_attach` then fails (apps crash) and whose frames get recycled into
    /// other live mappings (heap corruption). The owner holds an implicit
    /// reference from `create` until it exits.
    owner_dead: bool,
    frames: Vec<PhysFrame>,
    refcount: u32,
    attachments: Vec<Attachment>,
}

pub struct ShmRegistry {
    next_id: u64,
    segments: Vec<Segment>,
}

impl ShmRegistry {
    fn new() -> Self {
        ShmRegistry { next_id: 1, segments: Vec::new() }
    }

    /// Allocate a new zeroed segment of at least `size_bytes`, owned by `owner`.
    /// Returns its id. Enforces the per-segment cap and the per-process quotas.
    pub fn create(&mut self, size_bytes: usize, owner: ProcessId) -> Result<u64, ShmError> {
        let pages = (size_bytes + 0xFFF) / 0x1000;
        if pages == 0 || pages > MAX_SEG_PAGES {
            return Err(ShmError::TooLarge);
        }
        // Per-process quota (2.7): cap how many segments and how many bytes one
        // process may own concurrently.
        let mut owned_segs = 0usize;
        let mut owned_bytes = 0usize;
        for s in self.segments.iter().filter(|s| s.owner == owner) {
            owned_segs += 1;
            owned_bytes += s.frames.len() * 0x1000;
        }
        if owned_segs >= MAX_SHM_SEGMENTS_PER_PROCESS
            || owned_bytes + pages * 0x1000 > MAX_SHM_PER_PROCESS
        {
            return Err(ShmError::Quota);
        }
        let frames = memory::alloc_zeroed_frames(pages).ok_or(ShmError::OutOfMemory)?;
        let id = self.next_id;
        self.next_id += 1;
        self.segments.push(Segment { id, owner, owner_dead: false, frames, refcount: 0, attachments: Vec::new() });
        Ok(id)
    }

    /// The owner (creator) of segment `id`, for the attach ACL check (2.6).
    pub fn owner_of(&self, id: u64) -> Option<ProcessId> {
        self.segments.iter().find(|s| s.id == id).map(|s| s.owner)
    }

    /// Map segment `id` into `pid`'s address space (`pml4_phys`). Idempotent per
    /// process. Returns `(user_va, size_bytes)`.
    pub fn attach(&mut self, id: u64, pid: ProcessId, pml4_phys: u64) -> Result<(u64, usize), ShmError> {
        let idx = self.segments.iter().position(|s| s.id == id).ok_or(ShmError::NotFound)?;
        let pages = self.segments[idx].frames.len();
        if let Some(a) = self.segments[idx].attachments.iter().find(|a| a.pid == pid) {
            return Ok((a.va, pages * 0x1000));
        }
        let va = self.free_slot_va(pid).ok_or(ShmError::NoSlot)?;
        // Clone the frame list so the page-table write doesn't alias `self`.
        let frames: Vec<PhysFrame> = self.segments[idx].frames.clone();
        memory::map_frames_in_pml4(PhysAddr::new(pml4_phys), va, &frames).map_err(|_| ShmError::MapFailed)?;
        let seg = &mut self.segments[idx];
        seg.attachments.push(Attachment { pid, va, pages });
        seg.refcount += 1;
        Ok((va, pages * 0x1000))
    }

    /// Lowest attachment-slot VA not currently used by `pid`. Slots are per
    /// address space (each process has its own PML4), so detached slots are
    /// reused and the VA always stays inside the SHM window.
    fn free_slot_va(&self, pid: ProcessId) -> Option<u64> {
        let in_use = |va: u64| {
            self.segments.iter().any(|s| s.attachments.iter().any(|a| a.pid == pid && a.va == va))
        };
        (0..SHM_SLOTS).map(|n| SHM_USER_BASE + n * SHM_STRIDE).find(|&va| !in_use(va))
    }

    /// Unmap segment `id` from `pid`'s address space (no-op if not attached). The
    /// segment's frames are returned to the allocator only once it is fully dead —
    /// `refcount == 0` AND the owner has exited (see `try_free_segment`). Detaching
    /// the last attachment while the owner is still alive (e.g. the creator before
    /// it re-attaches) keeps the frames, since the owner may still use/re-map them.
    pub fn detach(&mut self, id: u64, pid: ProcessId, pml4_phys: u64) -> Result<(), ShmError> {
        let idx = self.segments.iter().position(|s| s.id == id).ok_or(ShmError::NotFound)?;
        let seg = &mut self.segments[idx];
        if let Some(pos) = seg.attachments.iter().position(|a| a.pid == pid) {
            let a = seg.attachments.remove(pos);
            let _ = memory::unmap_user_range(PhysAddr::new(pml4_phys), a.va, a.pages);
            // Before the segment's frames can be freed (below), no CPU may still
            // map them through this address space.
            crate::kernel::smp::shootdown_as(pml4_phys);
            seg.refcount = seg.refcount.saturating_sub(1);
            self.try_free_segment(idx);
        }
        Ok(())
    }

    /// Free segment at `idx` IFF it is fully dead: no live attachment
    /// (`refcount == 0`) AND its owner process has exited (`owner_dead`). Returns
    /// whether it was freed. This is the single chokepoint that guards every frame
    /// free, so a segment can never be reclaimed while its owner is alive (which
    /// would alias its frames into another mapping — the heap-corruption class).
    fn try_free_segment(&mut self, idx: usize) -> bool {
        let seg = &self.segments[idx];
        if seg.refcount == 0 && seg.owner_dead {
            let seg = self.segments.remove(idx);
            memory::free_frames(&seg.frames);
            true
        } else {
            false
        }
    }

    /// Process-exit cleanup: drop every attachment the dying `pid` held, mark any
    /// segment it OWNED as owner-dead, then free segments that are now fully dead
    /// (`refcount == 0` AND owner exited). A segment owned by a still-live process
    /// is NEVER freed here, even at refcount 0 — that closes the create→attach
    /// window where an unrelated exit would otherwise reclaim a live segment's
    /// frames (app `shm_attach` failures + frame-aliasing heap corruption).
    pub fn release_process(&mut self, pid: ProcessId) {
        let mut i = 0;
        while i < self.segments.len() {
            let seg = &mut self.segments[i];
            let before = seg.attachments.len();
            seg.attachments.retain(|a| a.pid != pid);
            let removed = (before - seg.attachments.len()) as u32;
            seg.refcount = seg.refcount.saturating_sub(removed);
            if seg.owner == pid {
                seg.owner_dead = true;
            }
            // try_free_segment removes the entry when it frees; only advance `i`
            // when nothing was removed (so we don't skip the shifted-down element).
            if !self.try_free_segment(i) {
                i += 1;
            }
        }
    }

    /// Total live attachment records (diagnostics: detects per-process leaks).
    pub fn attachment_count(&self) -> usize {
        self.segments.iter().map(|s| s.attachments.len()).sum()
    }
}

lazy_static! {
    pub static ref SHM_REGISTRY: Mutex<ShmRegistry> = Mutex::new(ShmRegistry::new());
}

/// Drop a dead process's SHM attachments (process-exit cleanup path).
pub fn release_process(pid: ProcessId) {
    SHM_REGISTRY.lock().release_process(pid);
}

/// Live attachment-record count (diagnostics).
pub fn attachment_count() -> usize {
    SHM_REGISTRY.lock().attachment_count()
}
