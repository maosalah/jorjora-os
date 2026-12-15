//! Compressed swap (zram-style): under memory pressure, cold private anonymous
//! pages are compressed into a RAM pool and their frames freed; a later touch
//! faults the page back in (decompress into a fresh frame).
//!
//! PTE encoding of a swapped page: NOT present, `PTE_SWAPPED` set, the slot index
//! in the address field (`slot << 12`), `PTE_SWAP_RO` if the page must come back
//! read-only (an `mprotect` happened while it was out).
//!
//! Candidates: present, user, writable, NX, private (refcount 1, not COW, not a
//! page-cache page), outside the shared fb/SHM/vDSO window, and COLD — the
//! accessed bit is used as a second-chance clock (a page seen accessed has the
//! bit cleared and is skipped this round).
//!
//! Multi-CPU safety (no per-page shootdown exists): swap-out is three-phase.
//!  1. Under the address-space (frame-allocator) lock: snapshot the page into a
//!     buffer, checksum + compress it into a PENDING slot that still records the
//!     original frame, and replace the PTE with the swap marker. The frame is NOT
//!     freed yet.
//!  2. With no lock held: broadcast a TLB shootdown, so no CPU keeps a stale
//!     translation for the page.
//!  3. Under the lock again: re-checksum the frame. Unchanged ⇒ commit (free the
//!     frame). Changed (a CPU wrote through a stale TLB entry between 1 and 2) ⇒
//!     put the original frame back in the PTE and drop the slot — nothing lost.
//! A fault, fork, munmap or exit that meets a still-PENDING slot resolves it on
//! the spot (restores / frees the original frame), and phase 3 then finds the
//! slot gone (generation check).
//!
//! Compressor: a small LZ77 (literal runs ≤128 bytes; matches 4..131 bytes at a
//! 1..4095 offset), plus a same-filled-page fast path (all-zero pages are by far
//! the most common). A page that does not compress to ≤ 3 KiB is skipped.
//! The pool lives in the kernel heap and is bounded (`budget_bytes`).
//!
//! Lock order: frame allocator → POOL (POOL is a leaf).

use alloc::vec::Vec;
use core::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use spin::Mutex;
use x86_64::structures::paging::{PageTable, PageTableFlags, PhysFrame};
use x86_64::PhysAddr;

use super::{PTE_COW, PTE_FILE, PTE_SWAPPED, PTE_SWAP_RO};

#[derive(Clone)]
enum Kind {
    /// Every u64 word of the page equals this pattern (0 = zero page).
    Fill(u64),
    /// LZ-compressed bytes (exact-size allocation).
    Lz(alloc::boxed::Box<[u8]>),
}

struct Pending {
    frame: u64,
    checksum: u64,
}

struct Slot {
    kind: Kind,
    refs: u32,
    gen: u32,
    pending: Option<Pending>,
}

struct Pool {
    slots: Vec<Option<Slot>>,
    free: Vec<u32>,
    bytes: usize,
    pages: usize,
    gen: u32,
}

static POOL: Mutex<Pool> = Mutex::new(Pool { slots: Vec::new(), free: Vec::new(), bytes: 0, pages: 0, gen: 0 });

static SWAP_OUTS: AtomicU64 = AtomicU64::new(0);
static SWAP_INS: AtomicU64 = AtomicU64::new(0);
static ABORTED: AtomicU64 = AtomicU64::new(0);
static POOL_BYTES: AtomicUsize = AtomicUsize::new(0);
static POOL_PAGES: AtomicUsize = AtomicUsize::new(0);
static RECLAIMING: AtomicBool = AtomicBool::new(false);
/// Clock-hand position: the address space (PML4) and VA the next reclaim scan
/// resumes at, so successive passes sweep every page instead of re-examining
/// the first few thousand leaves of one process.
static SCAN_PML4: AtomicU64 = AtomicU64::new(0);
static SCAN_VA: AtomicU64 = AtomicU64::new(0);

const SHARED_LO: u64 = 0x0000_6000_0000_0000;
const SHARED_HI: u64 = 0x0000_7000_0000_0000;
const MAX_COMPRESSED: usize = 3072;

/// (pages held, compressed bytes, swap-outs, swap-ins, aborted swap-outs)
pub fn stats() -> (u64, u64, u64, u64, u64) {
    (
        POOL_PAGES.load(Ordering::Relaxed) as u64,
        POOL_BYTES.load(Ordering::Relaxed) as u64,
        SWAP_OUTS.load(Ordering::Relaxed),
        SWAP_INS.load(Ordering::Relaxed),
        ABORTED.load(Ordering::Relaxed),
    )
}

/// Compressed-pool ceiling: 1/16 of usable RAM, between 1 and 16 MiB (the pool
/// lives in the fixed-size kernel heap).
fn budget_bytes() -> usize {
    let (_, usable, _, _) = super::phys_mem_summary();
    ((usable as usize * 4096) / 16).clamp(1 << 20, 16 << 20)
}

// ── Compressor ──────────────────────────────────────────────────────────────

fn checksum(page: &[u8]) -> u64 {
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    for c in page.chunks_exact(8) {
        let w = u64::from_le_bytes([c[0], c[1], c[2], c[3], c[4], c[5], c[6], c[7]]);
        h = (h ^ w).wrapping_mul(0x0000_0100_0000_01b3).rotate_left(29);
    }
    h
}

fn fill_pattern(page: &[u8]) -> Option<u64> {
    let first = u64::from_le_bytes(page[..8].try_into().ok()?);
    for c in page.chunks_exact(8) {
        if u64::from_le_bytes([c[0], c[1], c[2], c[3], c[4], c[5], c[6], c[7]]) != first {
            return None;
        }
    }
    Some(first)
}

fn emit_literals(out: &mut Vec<u8>, lit: &[u8]) {
    for chunk in lit.chunks(128) {
        out.push((chunk.len() - 1) as u8);
        out.extend_from_slice(chunk);
    }
}

/// LZ-compress one 4 KiB page. None if the result exceeds `MAX_COMPRESSED`.
pub fn compress(src: &[u8]) -> Option<Vec<u8>> {
    // Cheap incompressibility probe first: if the first KiB doesn't shrink by
    // at least ~1/8, the page is random-looking — don't spend a full pass on it
    // (this runs in the page-fault path with interrupts off).
    if src.len() > 1024 && compress_limit(&src[..1024], 896).is_none() {
        return None;
    }
    compress_limit(src, MAX_COMPRESSED)
}

fn compress_limit(src: &[u8], limit: usize) -> Option<Vec<u8>> {
    let n = src.len();
    let mut out = Vec::with_capacity(1024);
    let mut table = [u16::MAX; 1024];
    let mut i = 0usize;
    let mut lit_start = 0usize;
    while i + 4 <= n {
        let w = u32::from_le_bytes([src[i], src[i + 1], src[i + 2], src[i + 3]]);
        let h = (w.wrapping_mul(2_654_435_761) >> 22) as usize;
        let cand = table[h];
        table[h] = i as u16;
        if cand != u16::MAX {
            let c = cand as usize;
            if c < i && src[c..c + 4] == src[i..i + 4] {
                let mut len = 4;
                while i + len < n && len < 131 && src[c + len] == src[i + len] {
                    len += 1;
                }
                emit_literals(&mut out, &src[lit_start..i]);
                out.push(0x80 | (len - 4) as u8);
                out.extend_from_slice(&((i - c) as u16).to_le_bytes());
                i += len;
                lit_start = i;
                if out.len() > limit {
                    return None;
                }
                continue;
            }
        }
        i += 1;
        // Literal backlog alone already exceeds the limit.
        if out.len() + (i - lit_start) > limit {
            return None;
        }
    }
    emit_literals(&mut out, &src[lit_start..n]);
    if out.len() > limit {
        return None;
    }
    Some(out)
}

/// Decompress into a 4 KiB page. False on malformed input (never writes out of
/// bounds).
pub fn decompress(data: &[u8], dst: &mut [u8]) -> bool {
    let (mut p, mut o) = (0usize, 0usize);
    while p < data.len() {
        let c = data[p];
        p += 1;
        if c & 0x80 == 0 {
            let len = c as usize + 1;
            if p + len > data.len() || o + len > dst.len() {
                return false;
            }
            dst[o..o + len].copy_from_slice(&data[p..p + len]);
            p += len;
            o += len;
        } else {
            let len = (c & 0x7f) as usize + 4;
            if p + 2 > data.len() {
                return false;
            }
            let off = u16::from_le_bytes([data[p], data[p + 1]]) as usize;
            p += 2;
            if off == 0 || off > o || o + len > dst.len() {
                return false;
            }
            for k in 0..len {
                dst[o + k] = dst[o + k - off];
            }
            o += len;
        }
    }
    o == dst.len()
}

fn expand(kind: &Kind, dst: &mut [u8]) -> bool {
    match kind {
        Kind::Fill(w) => {
            for c in dst.chunks_exact_mut(8) {
                c.copy_from_slice(&w.to_le_bytes());
            }
            true
        }
        Kind::Lz(d) => decompress(d, dst),
    }
}

fn kind_bytes(k: &Kind) -> usize {
    match k {
        Kind::Fill(_) => 0,
        Kind::Lz(d) => d.len(),
    }
}

// ── Slot table ──────────────────────────────────────────────────────────────

fn remove_slot(pool: &mut Pool, slot: u32) -> Option<Slot> {
    let s = pool.slots.get_mut(slot as usize)?.take()?;
    pool.bytes -= kind_bytes(&s.kind);
    pool.pages -= 1;
    pool.free.push(slot);
    POOL_BYTES.store(pool.bytes, Ordering::Relaxed);
    POOL_PAGES.store(pool.pages, Ordering::Relaxed);
    Some(s)
}

/// Drop one reference to `slot` (its PTE is being cleared: munmap / exit).
/// Returns the original frame if the slot was still PENDING — the caller must
/// release that frame (it is still allocated to the leaf).
pub fn free_slot(slot: u32) -> Option<u64> {
    let mut pool = POOL.lock();
    let s = pool.slots.get_mut(slot as usize)?.as_mut()?;
    if s.refs > 1 {
        s.refs -= 1;
        return None;
    }
    remove_slot(&mut pool, slot).and_then(|s| s.pending.map(|p| p.frame))
}

/// `fork` is duplicating a swap marker. Ok(()) = the child now shares the slot.
/// Err(frame) = the slot was still PENDING: it has been cancelled and the caller
/// must put `frame` back into the parent's PTE (and treat the page as resident).
pub fn fork_ref(slot: u32) -> Result<(), Option<u64>> {
    let mut pool = POOL.lock();
    let Some(s) = pool.slots.get_mut(slot as usize).and_then(|s| s.as_mut()) else {
        return Err(None);
    };
    if s.pending.is_some() {
        let frame = remove_slot(&mut pool, slot).and_then(|s| s.pending.map(|p| p.frame));
        return Err(frame);
    }
    s.refs += 1;
    Ok(())
}

pub enum SwapIn {
    /// Bytes were decompressed into the destination frame.
    Decompressed,
    /// The slot was still pending: map this original frame back instead.
    Restore(u64),
    /// Slot missing / corrupt.
    Failed,
}

/// Fault-time swap-in: decompress `slot` into `dst` and drop the reference, or
/// hand back the original frame of a still-pending slot.
pub fn swap_in(slot: u32, dst: &mut [u8]) -> SwapIn {
    let mut pool = POOL.lock();
    let Some(s) = pool.slots.get_mut(slot as usize).and_then(|s| s.as_mut()) else {
        return SwapIn::Failed;
    };
    if let Some(p) = &s.pending {
        let f = p.frame;
        remove_slot(&mut pool, slot);
        return SwapIn::Restore(f);
    }
    if !expand(&s.kind, dst) {
        return SwapIn::Failed;
    }
    if s.refs > 1 {
        s.refs -= 1;
    } else {
        remove_slot(&mut pool, slot);
    }
    SWAP_INS.fetch_add(1, Ordering::Relaxed);
    SwapIn::Decompressed
}

/// Phase 1: compress `snapshot` (a copy of `frame`'s bytes) into a new pending
/// slot. Returns (slot, generation), or None if incompressible / over budget.
fn store_pending(snapshot: &[u8], frame: u64) -> Option<(u32, u32)> {
    let kind = match fill_pattern(snapshot) {
        Some(w) => Kind::Fill(w),
        None => Kind::Lz(compress(snapshot)?.into_boxed_slice()),
    };
    let mut pool = POOL.lock();
    if pool.bytes + kind_bytes(&kind) > budget_bytes() {
        return None;
    }
    pool.gen = pool.gen.wrapping_add(1);
    let gen = pool.gen;
    pool.bytes += kind_bytes(&kind);
    pool.pages += 1;
    POOL_BYTES.store(pool.bytes, Ordering::Relaxed);
    POOL_PAGES.store(pool.pages, Ordering::Relaxed);
    let slot = Slot { kind, refs: 1, gen, pending: Some(Pending { frame, checksum: checksum(snapshot) }) };
    let idx = match pool.free.pop() {
        Some(i) => {
            pool.slots[i as usize] = Some(slot);
            i
        }
        None => {
            if pool.slots.len() >= (1 << 30) {
                return None;
            }
            pool.slots.push(Some(slot));
            (pool.slots.len() - 1) as u32
        }
    };
    Some((idx, gen))
}

// ── Reclaim ─────────────────────────────────────────────────────────────────

struct Cand {
    pml4: u64,
    va: u64,
    slot: u32,
    gen: u32,
}

/// Phase 1 for one leaf: if it is a swappable private anonymous page (and cold,
/// unless `ignore_accessed`), compress it into a pending slot and replace the PTE
/// with the swap marker. Caller holds the frame-allocator lock.
fn try_pend(
    e: &mut x86_64::structures::paging::page_table::PageTableEntry,
    pml4: u64,
    va: u64,
    phys_off: u64,
    snap: &mut [u8],
    ignore_accessed: bool,
) -> Option<Cand> {
    let f = e.flags();
    if !f.contains(PageTableFlags::PRESENT)
        || !f.contains(PageTableFlags::USER_ACCESSIBLE)
        || f.contains(PageTableFlags::HUGE_PAGE)
        || (SHARED_LO..SHARED_HI).contains(&va)
        || !f.contains(PageTableFlags::WRITABLE)
        || !f.contains(PageTableFlags::NO_EXECUTE)
        || f.intersects(PTE_COW | PTE_FILE)
    {
        return None;
    }
    let frame = e.addr().as_u64();
    if super::frame_refcount(frame) != 1 {
        return None;
    }
    if f.contains(PageTableFlags::ACCESSED) && !ignore_accessed {
        // Second chance: clear and revisit next round.
        e.set_flags(f & !PageTableFlags::ACCESSED);
        return None;
    }
    unsafe {
        core::ptr::copy_nonoverlapping((phys_off + frame) as *const u8, snap.as_mut_ptr(), 4096);
    }
    let Some((slot, gen)) = store_pending(snap, frame) else {
        // Incompressible (or pool full): mark it recently-used so the clock
        // skips it next round instead of re-compressing it on every pass.
        e.set_flags(f | PageTableFlags::ACCESSED);
        return None;
    };
    e.set_addr(PhysAddr::new((slot as u64) << 12), PTE_SWAPPED);
    super::acct::uncharge(pml4, 1);
    super::acct::swapped_delta(pml4, 1);
    Some(Cand { pml4, va, slot, gen })
}

/// Walk one address space's user tables collecting up to `want` cold pages
/// (phase 1). Caller holds the frame-allocator lock.
#[allow(clippy::too_many_arguments)]
fn scan_table(
    table_phys: u64,
    kern_phys: Option<u64>,
    level: u8,
    va_base: u64,
    pml4: u64,
    phys_off: u64,
    want: usize,
    out: &mut Vec<Cand>,
    budget: &mut usize,
    attempts: &mut usize,
    snap: &mut [u8],
    start_va: u64,
    last_va: &mut u64,
) {
    let shift = match level {
        4 => 39,
        3 => 30,
        2 => 21,
        _ => 12,
    };
    let table = unsafe { &mut *((phys_off + table_phys) as *mut PageTable) };
    let kern = kern_phys.map(|k| unsafe { &*((phys_off + k) as *const PageTable) });
    let top = if level == 4 { 256 } else { 512 };
    for i in 0..top {
        if out.len() >= want || *budget == 0 || *attempts == 0 {
            return;
        }
        let e = &mut table[i];
        let f = e.flags();
        if !f.contains(PageTableFlags::PRESENT) || !f.contains(PageTableFlags::USER_ACCESSIBLE) {
            continue;
        }
        if let Some(k) = kern {
            let ke = &k[i];
            if ke.flags().contains(PageTableFlags::PRESENT) && ke.addr() == e.addr() {
                continue;
            }
        }
        let va = va_base | ((i as u64) << shift);
        if va.saturating_add(1u64 << shift) <= start_va {
            continue; // before the clock hand
        }
        if f.contains(PageTableFlags::HUGE_PAGE) {
            continue;
        }
        if level > 1 {
            if (SHARED_LO..SHARED_HI).contains(&va) {
                continue;
            }
            let ksub = kern.and_then(|k| {
                let ke = &k[i];
                if ke.flags().contains(PageTableFlags::PRESENT) && !ke.flags().contains(PageTableFlags::HUGE_PAGE) {
                    Some(ke.addr().as_u64())
                } else {
                    None
                }
            });
            scan_table(
                e.addr().as_u64(), ksub, level - 1, va, pml4, phys_off, want, out, budget, attempts, snap,
                start_va, last_va,
            );
            continue;
        }
        *budget -= 1;
        *last_va = va;
        let cold = !f.contains(PageTableFlags::ACCESSED);
        if let Some(c) = try_pend(e, pml4, va, phys_off, snap, false) {
            out.push(c);
        }
        if cold {
            *attempts = attempts.saturating_sub(1); // a compression was tried
        }
    }
}

/// Compress up to `target` cold anonymous pages from user address spaces and free
/// their frames. Returns the number of frames freed. Must be called with NO lock
/// held (it takes the process table, the frame-allocator lock and broadcasts a
/// TLB shootdown). Only one CPU reclaims at a time.
pub fn reclaim(target: usize) -> usize {
    if target == 0 || RECLAIMING.swap(true, Ordering::Acquire) {
        return 0;
    }
    let freed = reclaim_inner(target);
    RECLAIMING.store(false, Ordering::Release);
    freed
}

fn reclaim_inner(target: usize) -> usize {
    let phys_off = super::get_phys_offset();
    let kernel_pml4 = super::kernel_page_table_phys().map(|p| p.as_u64());
    if phys_off == 0 || kernel_pml4.is_none() {
        return 0;
    }
    // Snapshot the user address spaces (never hold the process table across the
    // frame lock: PROCESS_MANAGER → frame lock is the established order).
    let spaces: Vec<u64> = {
        let Some(pm) = crate::kernel::process::PROCESS_MANAGER.try_lock() else { return 0 };
        pm.list_processes()
            .iter()
            .filter(|p| p.pid > 1 && p.page_table_phys != 0 && Some(p.page_table_phys) != kernel_pml4)
            .filter(|p| p.state != crate::kernel::scheduler::ProcessState::Terminated)
            .map(|p| p.page_table_phys)
            .collect()
    };
    if spaces.is_empty() {
        return 0;
    }
    let mut cands: Vec<Cand> = Vec::new();
    {
        let _g = super::RUNTIME_FRAME_ALLOCATOR.lock();
        let hand = SCAN_PML4.load(Ordering::Relaxed);
        let (start, mut start_va) = match spaces.iter().position(|&p| p == hand) {
            Some(i) => (i, SCAN_VA.load(Ordering::Relaxed)),
            None => (0, 0),
        };
        let mut budget = 16_384usize; // leaves examined per call
        let mut attempts = target.saturating_add(target / 2).max(16); // compressions tried
        let mut snap = alloc::vec![0u8; 4096];
        let mut next = (spaces[(start + 1) % spaces.len()], 0u64);
        for k in 0..spaces.len() {
            let pml4 = spaces[(start + k) % spaces.len()];
            let mut last_va = start_va;
            scan_table(
                pml4, kernel_pml4, 4, 0, pml4, phys_off, target, &mut cands, &mut budget, &mut attempts,
                &mut snap, start_va, &mut last_va,
            );
            start_va = 0;
            if cands.len() >= target || budget == 0 || attempts == 0 {
                next = (pml4, last_va + 4096); // resume right after the last leaf
                break;
            }
            next = (spaces[(start + k + 1) % spaces.len()], 0);
        }
        SCAN_PML4.store(next.0, Ordering::Relaxed);
        SCAN_VA.store(next.1, Ordering::Relaxed);
    }
    commit(cands, phys_off)
}

/// `madvise(MADV_PAGEOUT)`: compress the swappable pages of
/// `[va, va + pages*4K)` in `pml4` now, regardless of their accessed bit.
pub fn pageout_range(pml4: u64, va: u64, pages: usize) -> usize {
    let phys_off = super::get_phys_offset();
    if phys_off == 0 || pages == 0 || RECLAIMING.swap(true, Ordering::Acquire) {
        return 0;
    }
    let mut cands: Vec<Cand> = Vec::new();
    {
        let _g = super::RUNTIME_FRAME_ALLOCATOR.lock();
        let table = unsafe { super::page_table_from_phys_mut(phys_off, PhysAddr::new(pml4)) };
        let mut snap = alloc::vec![0u8; 4096];
        for p in 0..pages.min(1 << 16) {
            let a = va + p as u64 * 4096;
            if a >= 0x0000_8000_0000_0000 {
                break;
            }
            let page = x86_64::structures::paging::Page::<x86_64::structures::paging::Size4KiB>::containing_address(
                x86_64::VirtAddr::new(a),
            );
            if let Ok(e) = super::user_leaf_entry_mut(table, page, phys_off) {
                if let Some(c) = try_pend(e, pml4, a, phys_off, &mut snap, true) {
                    cands.push(c);
                }
            }
        }
    }
    let n = commit(cands, phys_off);
    RECLAIMING.store(false, Ordering::Release);
    n
}

/// Phases 2 and 3 for the pending candidates. Returns frames freed.
fn commit(cands: Vec<Cand>, phys_off: u64) -> usize {
    if cands.is_empty() {
        return 0;
    }
    // Phase 2: no CPU may keep a stale translation for the pages.
    crate::kernel::smp::shootdown_all_tlbs();
    x86_64::instructions::tlb::flush_all();

    // Phase 3.
    let mut freed = 0usize;
    let mut g = super::RUNTIME_FRAME_ALLOCATOR.lock();
    let Some(alloc) = g.as_mut() else { return 0 };
    for c in cands {
        let decision = {
            let mut pool = POOL.lock();
            match pool.slots.get_mut(c.slot as usize).and_then(|s| s.as_mut()) {
                Some(s) if s.gen == c.gen && s.pending.is_some() => {
                    let p = s.pending.as_ref().unwrap();
                    let now = unsafe { core::slice::from_raw_parts((phys_off + p.frame) as *const u8, 4096) };
                    let f = p.frame;
                    if checksum(now) == p.checksum {
                        s.pending = None;
                        Some((true, f))
                    } else {
                        remove_slot(&mut pool, c.slot);
                        Some((false, f))
                    }
                }
                _ => None, // resolved meanwhile (fault / fork / unmap / exit)
            }
        };
        match decision {
            Some((true, frame)) => {
                alloc.deallocate_frame(PhysFrame::containing_address(PhysAddr::new(frame)));
                SWAP_OUTS.fetch_add(1, Ordering::Relaxed);
                freed += 1;
            }
            Some((false, frame)) => {
                // Written through a stale TLB entry: put the frame back.
                ABORTED.fetch_add(1, Ordering::Relaxed);
                let pml4 = unsafe { super::page_table_from_phys_mut(phys_off, PhysAddr::new(c.pml4)) };
                let page = x86_64::structures::paging::Page::<x86_64::structures::paging::Size4KiB>::containing_address(
                    x86_64::VirtAddr::new(c.va),
                );
                if let Ok(leaf) = super::user_leaf_entry_mut(pml4, page, phys_off) {
                    let lf = leaf.flags();
                    if !lf.contains(PageTableFlags::PRESENT)
                        && lf.contains(PTE_SWAPPED)
                        && leaf.addr().as_u64() >> 12 == c.slot as u64
                    {
                        leaf.set_frame(PhysFrame::containing_address(PhysAddr::new(frame)), restore_flags(lf));
                        super::acct::add_resident(c.pml4, 1);
                        super::acct::swapped_delta(c.pml4, -1);
                        continue;
                    }
                }
                // Leaf no longer ours — release the frame.
                alloc.deallocate_frame(PhysFrame::containing_address(PhysAddr::new(frame)));
            }
            None => {}
        }
    }
    drop(g);
    if freed > 0 {
        crate::serial_println!(
            "[zram] compressed {} pages (pool {} pages / {} KiB)",
            freed,
            POOL_PAGES.load(Ordering::Relaxed),
            POOL_BYTES.load(Ordering::Relaxed) / 1024
        );
    }
    freed
}

/// PTE flags for a page coming back from a swap marker `marker`.
pub fn restore_flags(marker: PageTableFlags) -> PageTableFlags {
    let mut f = PageTableFlags::PRESENT
        | PageTableFlags::USER_ACCESSIBLE
        | PageTableFlags::NO_EXECUTE
        | PageTableFlags::ACCESSED;
    if !marker.contains(PTE_SWAP_RO) {
        f |= PageTableFlags::WRITABLE | PageTableFlags::DIRTY;
    }
    f
}
