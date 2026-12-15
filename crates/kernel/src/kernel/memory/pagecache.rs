//! Page cache: a bounded cache of 4 KiB file pages, keyed by (canonical VFS path,
//! page index), backing memory-mapped files.
//!
//! Every cached page owns one reference on its physical frame. A mapping of the
//! page (`mmap` of the file, in any number of processes) takes an extra
//! reference, so all mappers of one file share one frame per page:
//!  - `MAP_SHARED` maps the cache frame itself (writable if allowed), so writes
//!    by one process are seen by every other mapper immediately. Dirty pages are
//!    found through the PTE dirty bit (`harvest`), marked dirty here, and written
//!    back to the VFS + disk on `msync` / `munmap` / process exit (deferred to the
//!    next memory syscall, see `take_pending`).
//!  - `MAP_PRIVATE` maps the cache frame read-only (+ COW marker when writable),
//!    so the first write gives the process a private copy and the cache stays
//!    pristine.
//!
//! The cache is bounded (`capacity()`, ~1/16 of RAM, 256..16384 pages). When it
//! is over capacity, or the system is short of frames (`shrink`), CLEAN pages
//! that no process maps (refcount == 1) are evicted least-recently-used first.
//! Dirty or mapped pages are never evicted.
//!
//! Coherence with `write()`: the in-kernel VFS keeps whole files in RAM and is
//! the authority for `read()`/`write()` (so `read()` is already served from RAM;
//! the cache adds frame sharing between mappers, not a second read path). A
//! clean cache page that no process currently maps is re-validated against the
//! VFS when it is faulted in again and when the file is mapped again, and
//! refreshed if a `write()` changed it. Pages that are mapped are not refreshed
//! (a shared mapper's un-harvested writes must not be clobbered), so a `write()`
//! to a file is not visible through mappings that already exist — and shared
//! mapping writes reach `read()` after msync/munmap/exit write-back.
//!
//! Lock order: CACHE → FILESYSTEM → frame allocator. Nothing here is called with
//! the frame-allocator lock held.

use alloc::collections::BTreeMap;
use alloc::string::String;
use alloc::vec;
use alloc::vec::Vec;
use core::sync::atomic::{AtomicU64, Ordering};
use spin::{Mutex, MutexGuard};
use x86_64::structures::paging::{FrameAllocator, PhysFrame};
use x86_64::PhysAddr;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CacheError {
    /// No physical frame available (caller runs OOM handling).
    NoMemory,
    /// File missing / not readable, or the page is past end of file.
    NotFound,
    /// A lock could not be taken without blocking (kernel-mode prefault).
    WouldBlock,
}

struct CPage {
    frame: u64,
    dirty: bool,
    last_use: u64,
}

struct Cache {
    files: BTreeMap<String, BTreeMap<u64, CPage>>,
    pages: usize,
    clock: u64,
    /// Files whose dirty pages await write-back (exit-time harvest).
    pending: Vec<String>,
}

static CACHE: Mutex<Cache> = Mutex::new(Cache {
    files: BTreeMap::new(),
    pages: 0,
    clock: 0,
    pending: Vec::new(),
});

static HITS: AtomicU64 = AtomicU64::new(0);
static MISSES: AtomicU64 = AtomicU64::new(0);
static EVICTIONS: AtomicU64 = AtomicU64::new(0);
static WRITEBACKS: AtomicU64 = AtomicU64::new(0);

fn lock_maybe<T>(m: &Mutex<T>, block: bool) -> Option<MutexGuard<'_, T>> {
    if block {
        return Some(m.lock());
    }
    for _ in 0..20_000 {
        if let Some(g) = m.try_lock() {
            return Some(g);
        }
        core::hint::spin_loop();
    }
    None
}

/// Maximum number of cached pages.
pub fn capacity() -> usize {
    let (_, usable, _, _) = super::phys_mem_summary();
    ((usable / 16) as usize).clamp(256, 16384)
}

/// (cached pages, dirty pages, hits, misses, evictions, write-backs)
pub fn stats() -> (u64, u64, u64, u64, u64, u64) {
    let (pages, dirty) = match CACHE.try_lock() {
        Some(c) => (
            c.pages as u64,
            c.files.values().flat_map(|f| f.values()).filter(|p| p.dirty).count() as u64,
        ),
        None => (0, 0),
    };
    (
        pages,
        dirty,
        HITS.load(Ordering::Relaxed),
        MISSES.load(Ordering::Relaxed),
        EVICTIONS.load(Ordering::Relaxed),
        WRITEBACKS.load(Ordering::Relaxed),
    )
}

/// Length of `key` in the VFS, or None if it is missing.
pub fn file_len(key: &str, block: bool) -> Result<usize, CacheError> {
    let fs = lock_maybe(&*crate::servers::filesystem::FILESYSTEM, block).ok_or(CacheError::WouldBlock)?;
    fs.read_file(key).map(|d| d.len()).map_err(|_| CacheError::NotFound)
}

/// Copy page `idx` of `key` out of the VFS into `buf` (zero-padded past EOF).
fn read_vfs_page(key: &str, idx: u64, buf: &mut [u8], block: bool) -> Result<(), CacheError> {
    let fs = lock_maybe(&*crate::servers::filesystem::FILESYSTEM, block).ok_or(CacheError::WouldBlock)?;
    let data = fs.read_file(key).map_err(|_| CacheError::NotFound)?;
    let off = (idx as usize).saturating_mul(4096);
    if off >= data.len() {
        return Err(CacheError::NotFound);
    }
    let end = (off + 4096).min(data.len());
    buf[..end - off].copy_from_slice(&data[off..end]);
    for b in &mut buf[end - off..] {
        *b = 0;
    }
    Ok(())
}

#[inline]
fn frame_ptr(frame: u64) -> *mut u8 {
    (super::get_phys_offset() + frame) as *mut u8
}

fn free_frame_list(frames: &[u64]) {
    if frames.is_empty() {
        return;
    }
    let mut g = super::RUNTIME_FRAME_ALLOCATOR.lock();
    if let Some(a) = g.as_mut() {
        for &f in frames {
            a.deallocate_frame(PhysFrame::containing_address(PhysAddr::new(f)));
        }
    }
}

/// Evict clean, unmapped pages (LRU) until at most `target` pages remain or no
/// candidate is left. Returns the frames to free (caller frees them after
/// dropping CACHE — or while holding it; CACHE → frame lock is allowed).
fn evict_to(c: &mut Cache, target: usize, max: usize) -> Vec<u64> {
    let mut out = Vec::new();
    if c.pages <= target {
        return out;
    }
    let mut cands: Vec<(u64, String, u64)> = Vec::new();
    for (k, f) in c.files.iter() {
        for (&idx, p) in f.iter() {
            if !p.dirty && super::frame_refcount(p.frame) == 1 {
                cands.push((p.last_use, k.clone(), idx));
            }
        }
    }
    cands.sort_unstable_by_key(|c| c.0);
    let want = (c.pages - target).min(max);
    for (_, k, idx) in cands.into_iter().take(want) {
        if let Some(f) = c.files.get_mut(&k) {
            if let Some(p) = f.remove(&idx) {
                out.push(p.frame);
                c.pages -= 1;
            }
            if f.is_empty() {
                c.files.remove(&k);
            }
        }
    }
    EVICTIONS.fetch_add(out.len() as u64, Ordering::Relaxed);
    out
}

/// Under memory pressure: drop up to `n` clean, unmapped cache pages. Returns the
/// number of frames returned to the allocator.
pub fn shrink(n: usize) -> usize {
    let frames = {
        let Some(mut c) = CACHE.try_lock() else { return 0 };
        evict_to(&mut c, 0, n)
    };
    free_frame_list(&frames);
    frames.len()
}

/// Return the frame for page `idx` of file `key`, loading it from the VFS on a
/// miss, with ONE EXTRA reference taken for the caller's mapping (the caller
/// must map it or drop that reference via `deallocate_frame`).
pub fn get_page(key: &str, idx: u64, block: bool) -> Result<u64, CacheError> {
    let mut buf = vec![0u8; 4096];
    // Hit?
    {
        let mut c = lock_maybe(&CACHE, block).ok_or(CacheError::WouldBlock)?;
        c.clock += 1;
        let now = c.clock;
        if let Some(p) = c.files.get_mut(key).and_then(|f| f.get_mut(&idx)) {
            p.last_use = now;
            let frame = p.frame;
            if !p.dirty && super::frame_refcount(frame) == 1 {
                // Re-validate a clean, currently-unmapped page against the VFS (a
                // write() since it was cached) and refresh it in place. A page
                // that is mapped is left alone: a shared mapper may have written
                // it without the dirty bit having been harvested yet.
                match read_vfs_page(key, idx, &mut buf, block) {
                    Ok(()) => unsafe {
                        let dst = core::slice::from_raw_parts_mut(frame_ptr(frame), 4096);
                        if dst != &buf[..] {
                            dst.copy_from_slice(&buf);
                        }
                    },
                    Err(CacheError::WouldBlock) => {}
                    Err(e) => return Err(e),
                }
            }
            super::frame_incref(frame);
            HITS.fetch_add(1, Ordering::Relaxed);
            return Ok(frame);
        }
    }
    // Miss: read the page, then allocate + fill a frame with no lock held.
    MISSES.fetch_add(1, Ordering::Relaxed);
    read_vfs_page(key, idx, &mut buf, block)?;
    let frame = {
        let mut g = lock_maybe(&*super::RUNTIME_FRAME_ALLOCATOR, block).ok_or(CacheError::WouldBlock)?;
        let a = g.as_mut().ok_or(CacheError::NoMemory)?;
        let f = a.allocate_frame().ok_or(CacheError::NoMemory)?;
        super::MEMORY_STATS.record_frame_allocation();
        f.start_address().as_u64()
    };
    unsafe {
        core::ptr::copy_nonoverlapping(buf.as_ptr(), frame_ptr(frame), 4096);
    }
    let Some(mut c) = lock_maybe(&CACHE, block) else {
        free_frame_list(&[frame]);
        return Err(CacheError::WouldBlock);
    };
    c.clock += 1;
    let now = c.clock;
    if let Some(p) = c.files.get_mut(key).and_then(|f| f.get_mut(&idx)) {
        // Raced with another loader — use theirs, drop ours.
        p.last_use = now;
        let existing = p.frame;
        super::frame_incref(existing);
        drop(c);
        free_frame_list(&[frame]);
        return Ok(existing);
    }
    c.files
        .entry(String::from(key))
        .or_insert_with(BTreeMap::new)
        .insert(idx, CPage { frame, dirty: false, last_use: now });
    c.pages += 1;
    super::frame_incref(frame); // the caller's mapping reference
    let cap = capacity();
    let victims = if c.pages > cap { evict_to(&mut c, cap - cap / 8, usize::MAX) } else { Vec::new() };
    drop(c);
    free_frame_list(&victims);
    Ok(frame)
}

/// Re-validate every CLEAN cached page of `key` against the VFS (called when the
/// file is mapped again): refresh pages a `write()` changed, drop pages of a file
/// that no longer exists / shrank (only if unmapped).
pub fn revalidate_file(key: &str) {
    let mut buf = vec![0u8; 4096];
    let mut drop_frames = Vec::new();
    {
        let mut c = CACHE.lock();
        let Some(f) = c.files.get_mut(key) else { return };
        let idxs: Vec<u64> = f.keys().copied().collect();
        let mut removed = 0usize;
        for idx in idxs {
            let Some(p) = f.get(&idx) else { continue };
            if p.dirty || super::frame_refcount(p.frame) != 1 {
                continue; // dirty, or mapped (see get_page)
            }
            let frame = p.frame;
            match read_vfs_page(key, idx, &mut buf, true) {
                Ok(()) => unsafe {
                    let dst = core::slice::from_raw_parts_mut(frame_ptr(frame), 4096);
                    if dst != &buf[..] {
                        dst.copy_from_slice(&buf);
                    }
                },
                Err(_) => {
                    f.remove(&idx);
                    drop_frames.push(frame);
                    removed += 1;
                }
            }
        }
        let empty = f.is_empty();
        c.pages -= removed;
        if empty {
            c.files.remove(key);
        }
    }
    free_frame_list(&drop_frames);
}

/// Mark pages of `key` dirty (their mapping PTEs had the dirty bit set).
pub fn mark_dirty(key: &str, idxs: &[u64], block: bool) -> bool {
    if idxs.is_empty() {
        return true;
    }
    let Some(mut c) = lock_maybe(&CACHE, block) else { return false };
    if let Some(f) = c.files.get_mut(key) {
        for i in idxs {
            if let Some(p) = f.get_mut(i) {
                p.dirty = true;
            }
        }
    }
    true
}

/// Queue `key` for a deferred write-back (exit-time harvest).
pub fn add_pending(key: &str, block: bool) {
    if let Some(mut c) = lock_maybe(&CACHE, block) {
        if !c.pending.iter().any(|k| k == key) {
            c.pending.push(String::from(key));
        }
    }
}

/// Take the deferred write-back queue.
pub fn take_pending() -> Vec<String> {
    match CACHE.try_lock() {
        Some(mut c) => core::mem::take(&mut c.pending),
        None => Vec::new(),
    }
}

/// Collect a snapshot of every dirty page of `key` and mark them clean. The
/// caller writes the bytes back to the VFS / disk.
pub fn collect_dirty(key: &str) -> Vec<(u64, Vec<u8>)> {
    let mut out = Vec::new();
    let mut c = CACHE.lock();
    if let Some(f) = c.files.get_mut(key) {
        for (&idx, p) in f.iter_mut() {
            if p.dirty {
                let mut v = vec![0u8; 4096];
                unsafe {
                    core::ptr::copy_nonoverlapping(frame_ptr(p.frame), v.as_mut_ptr(), 4096);
                }
                out.push((idx, v));
                p.dirty = false;
            }
        }
    }
    WRITEBACKS.fetch_add(out.len() as u64, Ordering::Relaxed);
    out
}
