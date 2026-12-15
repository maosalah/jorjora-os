//! Memory-management syscalls: `brk`, `mmap` (anonymous and file-backed),
//! `munmap`, `mprotect`, `msync`, `madvise`, `setrlimit`/`getrlimit` and the
//! `meminfo` / `proc_meminfo` statistics.
//!
//! Anonymous memory is demand-zero backed: a grown `brk` range and an anonymous
//! `mmap` region get demand-zero markers (`memory::install_demand_zero_range`)
//! and the page-fault handler allocates + zeroes each frame on first touch.
//!
//! File mappings (`mmap` with an fd, `MAP_SHARED` or `MAP_PRIVATE`) are VMA-backed
//! and faulted in lazily from the page cache (`memory::pagecache`): every mapper
//! of a file shares one frame per page. `MAP_PRIVATE` pages are copy-on-write;
//! `MAP_SHARED` writes land in the cache frame and are written back to the VFS and
//! the disk on `msync`, on `munmap`, and (deferred to the next memory syscall) when
//! the process exits. Only regular files of the in-kernel VFS can be mapped
//! (fsd-served trees and non-regular files → ENXIO).
//!
//! W^X is enforced: requesting an executable mapping is refused (mapped pages are
//! always NX). `RLIMIT_AS` (and a sandbox's `max_memory`) is enforced here against
//! the VMA list; `RLIMIT_RSS` is enforced by the page-fault path.

use alloc::string::String;
use alloc::vec::Vec;
use x86_64::PhysAddr;

use crate::kernel::memory::protection::{FileBacking, MemoryRegion, ProtectionFlags, RegionType, ADDRESS_SPACES};
use crate::kernel::memory::{acct, pagecache};
use crate::kernel::scheduler::ProcessId;
use crate::kernel::security::Capability;
use crate::servers::filesystem::{FileType, FILESYSTEM};

use super::abi::{SyscallError, SyscallResult};
use super::copy::copy_object_to_user;
use super::fd::FD_TABLES;

const PAGE: u64 = 0x1000;
const PROT_WRITE: u64 = mikro_abi::PROT_WRITE;
const PROT_EXEC: u64 = mikro_abi::PROT_EXEC;
/// Upper bound on a single mmap / brk growth (kernel-DoS guard).
const MAX_MAP_LEN: u64 = 256 * 1024 * 1024;
/// End of the mmap window: the shared framebuffer/MMIO/SHM/vDSO window
/// (`memory`'s `SHARED_LO`) starts here.
const MMAP_TOP: u64 = 0x0000_6000_0000_0000;

#[inline]
fn page_up(v: u64) -> u64 {
    (v + PAGE - 1) & !(PAGE - 1)
}

/// The caller's PML4 physical base (fetched before taking the address-space lock
/// to avoid nesting `PROCESS_MANAGER` inside `ADDRESS_SPACES`).
fn pml4_phys_of(pid: ProcessId) -> Result<PhysAddr, SyscallError> {
    let pm = crate::kernel::process::PROCESS_MANAGER.lock();
    let phys = pm.get_process(pid).map(|p| p.page_table_phys).ok_or(SyscallError::ESRCH)?;
    if phys == 0 {
        return Err(SyscallError::EFAULT);
    }
    Ok(PhysAddr::new(phys))
}

/// Effective RLIMIT_AS (explicit limit ∧ sandbox cap) for an address space.
fn as_limit(pml4: PhysAddr) -> u64 {
    acct::prepare(pml4.as_u64());
    acct::get(pml4.as_u64()).map(|e| e.as_limit_bytes()).unwrap_or(u64::MAX)
}

// ── Write-back ───────────────────────────────────────────────────────────────

/// Write the dirty page-cache pages of `key` back into the VFS and to disk.
fn writeback_file(key: &str) -> Result<(), SyscallError> {
    let dirty = pagecache::collect_dirty(key);
    if dirty.is_empty() {
        return Ok(());
    }
    let content = {
        let mut fs = FILESYSTEM.lock();
        let mut content = match fs.snapshot_for_write(key) {
            Ok(c) => c,
            Err(_) => {
                crate::serial_println!("[mmap] write-back: {} no longer exists — {} dirty pages dropped", key, dirty.len());
                return Err(SyscallError::EIO);
            }
        };
        let len = content.len();
        for (idx, data) in &dirty {
            let off = (*idx as usize).saturating_mul(4096);
            if off >= len {
                continue; // file shrank under the mapping: drop the tail
            }
            let n = (len - off).min(4096);
            content[off..off + n].copy_from_slice(&data[..n]);
        }
        fs.write_file(key, &content).map_err(super::fs_error_to_syscall)?;
        content
    };
    super::persist::sync_content_to_disk(key, &content)
}

/// Write back files queued by exiting processes (their shared mappings were
/// harvested at teardown, where disk I/O is not allowed).
fn flush_pending_writebacks() {
    for key in pagecache::take_pending() {
        let _ = writeback_file(&key);
    }
}

/// MAP_SHARED file regions overlapping `[lo, hi)`: (key, file offset of the
/// overlap start, overlap start VA, overlap pages).
fn shared_file_overlaps(pid: ProcessId, lo: u64, hi: u64) -> Vec<(String, u64, u64, usize)> {
    let spaces = ADDRESS_SPACES.lock();
    let Some(space) = spaces.get(&pid) else { return Vec::new() };
    space
        .regions
        .iter()
        .filter_map(|r| {
            let f = r.file.as_ref().filter(|f| f.shared)?;
            let (s, e) = (r.start.as_u64(), r.end_u64());
            let (os, oe) = (s.max(lo), e.min(hi));
            if os >= oe {
                return None;
            }
            Some((f.key.clone(), f.offset + (os - s), os, ((oe - os) / PAGE) as usize))
        })
        .collect()
}

/// Move the hardware dirty bits of the shared file mappings in `[lo, hi)` into
/// the page cache. Returns the affected files.
fn harvest_range(pid: ProcessId, pml4: PhysAddr, lo: u64, hi: u64) -> Vec<String> {
    let mut keys: Vec<String> = Vec::new();
    for (key, foff, start, pages) in shared_file_overlaps(pid, lo, hi) {
        let dirty = crate::kernel::memory::harvest_dirty_shared(pml4, start, pages, true);
        if !dirty.is_empty() {
            let idxs: Vec<u64> = dirty.iter().map(|p| foff / PAGE + p).collect();
            pagecache::mark_dirty(&key, &idxs, true);
        }
        if !keys.iter().any(|k| *k == key) {
            keys.push(key);
        }
    }
    keys
}

// ── brk / mmap / munmap / mprotect ───────────────────────────────────────────

/// `brk(new_break)` — query (new_break == 0 returns the current break) or move the
/// program break. Growth is backed lazily by demand-zero pages. Returns the
/// resulting break, or EINVAL if out of range / ENOMEM if the mapping failed or
/// RLIMIT_AS would be exceeded.
pub(super) fn sys_brk(pid: ProcessId, new_break: u64) -> SyscallResult {
    let pml4 = pml4_phys_of(pid)?;
    let limit = as_limit(pml4);
    let mut spaces = ADDRESS_SPACES.lock();
    let space = spaces.get_mut(&pid).ok_or(SyscallError::ESRCH)?;
    let cur = space.heap_end.as_u64();
    if new_break == 0 {
        return Ok(cur as i64);
    }
    let heap_start = space.heap_start.as_u64();
    let stack_bottom = space.stack_bottom.as_u64();
    if new_break < heap_start || new_break >= stack_bottom || new_break - heap_start > MAX_MAP_LEN {
        return Err(SyscallError::EINVAL);
    }
    let want = (page_up(new_break) - heap_start) as usize;
    if new_break > cur {
        // RLIMIT_AS: the heap region grows to `want` bytes.
        let heap_now = space
            .regions
            .iter()
            .find(|r| r.region_type == RegionType::Heap)
            .map(|r| r.size as u64)
            .unwrap_or(0);
        let growth = (want as u64).saturating_sub(heap_now);
        if space.virtual_size().saturating_add(growth) > limit {
            return Err(SyscallError::ENOMEM);
        }
        let start = page_up(cur);
        let end = page_up(new_break);
        if end > start {
            let pages = ((end - start) / PAGE) as usize;
            if !crate::kernel::memory::install_demand_zero_range(pml4, start, pages) {
                return Err(SyscallError::ENOMEM);
            }
        }
    }
    // Shrinking just lowers the break; the pages are reclaimed at process exit.
    space.heap_end = x86_64::VirtAddr::new(new_break);
    // Keep the heap region (what syscall pointer validation checks) in step
    // with the break.
    if let Some(r) = space.regions.iter_mut().find(|r| r.region_type == RegionType::Heap) {
        r.size = r.size.max(want);
    }
    Ok(new_break as i64)
}

/// `mmap(addr_hint, len, prot, flags, fd, offset)`. The hint is ignored; the
/// region is bump-allocated in the process mmap window.
///  - anonymous (`MAP_ANONYMOUS`, or no `MAP_SHARED`/`MAP_PRIVATE`): demand-zero.
///  - file (`MAP_SHARED`/`MAP_PRIVATE` with `fd`, page-aligned `offset`): backed
///    by the page cache. The fd must be readable; `MAP_SHARED` + `PROT_WRITE`
///    needs a writable fd (EACCES). Only in-kernel VFS regular files (ENXIO).
/// Returns the base VA. Executable mappings are refused (W^X).
pub(super) fn sys_mmap(pid: ProcessId, _addr: u64, len: u64, prot: u64, flags: u64, fd: u64, offset: u64) -> SyscallResult {
    flush_pending_writebacks();
    if len == 0 || len > MAX_MAP_LEN {
        return Err(SyscallError::EINVAL);
    }
    if prot & PROT_EXEC != 0 {
        return Err(SyscallError::EPERM); // W^X: no executable mappings
    }
    let pml4 = pml4_phys_of(pid)?;
    let pages = (page_up(len) / PAGE) as usize;
    let file_map = flags & mikro_abi::MAP_ANONYMOUS == 0
        && flags & (mikro_abi::MAP_SHARED | mikro_abi::MAP_PRIVATE) != 0;

    let mut pflags = ProtectionFlags::READ | ProtectionFlags::USER;
    if prot & PROT_WRITE != 0 {
        pflags |= ProtectionFlags::WRITE;
    }

    let backing = if file_map {
        if offset % PAGE != 0 {
            return Err(SyscallError::EINVAL);
        }
        crate::kernel::security::check_permission(pid, Capability::FS_READ)?;
        let (path, readable, writable) = {
            let tables = FD_TABLES.lock();
            let table = tables.get(&pid).ok_or(SyscallError::EBADF)?;
            let f = table.get(fd as i32)?.as_file().map_err(|_| SyscallError::ENXIO)?;
            (f.path.clone(), f.readable, f.writable)
        };
        if !readable {
            return Err(SyscallError::EACCES);
        }
        let shared = flags & mikro_abi::MAP_SHARED != 0;
        if shared && prot & PROT_WRITE != 0 && !writable {
            return Err(SyscallError::EACCES);
        }
        if super::fs::fsd_serves(&path) {
            return Err(SyscallError::ENXIO);
        }
        let key = {
            let fs = FILESYSTEM.lock();
            let info = fs.stat(&path).map_err(super::fs_error_to_syscall)?;
            if info.file_type != FileType::Regular {
                return Err(SyscallError::ENXIO);
            }
            fs.canonical_path(&path)
        };
        // A file mapped again sees writes made with write() since its pages
        // were cached (for pages no one currently maps).
        pagecache::revalidate_file(&key);
        Some(FileBacking { key, offset, shared, fd_writable: writable })
    } else {
        None
    };

    let limit = as_limit(pml4);
    let base = {
        let mut spaces = ADDRESS_SPACES.lock();
        let space = spaces.get_mut(&pid).ok_or(SyscallError::ESRCH)?;
        if space.virtual_size().saturating_add(pages as u64 * PAGE) > limit {
            return Err(SyscallError::ENOMEM);
        }
        let base = space.mmap_next.as_u64();
        // The bump cursor never comes back down (munmap frees VA but not the
        // cursor), so a mmap+munmap loop would otherwise walk it into the
        // SHM/framebuffer/vDSO window, the stack, and finally past the canonical
        // user half (`VirtAddr::new` panic).
        let next = base + (pages as u64 + 1) * PAGE;
        if next > MMAP_TOP {
            return Err(SyscallError::ENOMEM);
        }
        // Reserve the window slot (page-aligned, with a one-page gap as a guard).
        space.mmap_next = x86_64::VirtAddr::new(next);
        // Register the mapping so faults and syscall pointer validation accept
        // addresses inside it (they consult the region list).
        let start = x86_64::VirtAddr::new(base);
        let region = match &backing {
            Some(b) => MemoryRegion::new_file(start, pages * PAGE as usize, ProtectionFlags::new(pflags), b.clone()),
            None => MemoryRegion::new(start, pages * PAGE as usize, RegionType::Anonymous, ProtectionFlags::new(pflags)),
        };
        let _ = space.add_region(region);
        base
    };
    if backing.is_none() && !crate::kernel::memory::install_demand_zero_range(pml4, base, pages) {
        if let Some(space) = ADDRESS_SPACES.lock().get_mut(&pid) {
            space.remove_mapped_range(base, base + pages as u64 * PAGE);
        }
        return Err(SyscallError::ENOMEM);
    }
    Ok(base as i64)
}

/// `munmap(addr, len)` — unmap a previously-mapped range. Dirty MAP_SHARED pages
/// are written back first; the leaves are cleared AND their private backing
/// frames returned to the allocator (page-cache frames just lose a reference), so
/// an `mmap`+touch+`munmap` loop cannot leak physical RAM.
pub(super) fn sys_munmap(pid: ProcessId, addr: u64, len: u64) -> SyscallResult {
    if addr == 0 || addr % PAGE != 0 || len == 0 {
        return Err(SyscallError::EINVAL);
    }
    let pml4 = pml4_phys_of(pid)?;
    let pages = (page_up(len) / PAGE) as usize;
    let hi = addr.saturating_add(pages as u64 * PAGE);
    let keys = harvest_range(pid, pml4, addr, hi);
    let _ = crate::kernel::memory::unmap_and_reclaim_user_range(pml4, addr, pages);
    if let Some(space) = ADDRESS_SPACES.lock().get_mut(&pid) {
        space.remove_mapped_range(addr, hi);
    }
    for k in keys {
        let _ = writeback_file(&k);
    }
    flush_pending_writebacks();
    Ok(0)
}

/// `mprotect(addr, len, prot)` — adjust protection. W^X is enforced (any
/// executable request is refused). A read-only request is genuinely applied to
/// the resident pages; a read-write request restores writability — except that
/// pages shared with another address space or the page cache stay copy-on-write.
/// `PROT_WRITE` on a MAP_SHARED mapping of a read-only fd is EACCES.
pub(super) fn sys_mprotect(pid: ProcessId, addr: u64, len: u64, prot: u64) -> SyscallResult {
    if addr == 0 || addr % PAGE != 0 || len == 0 {
        return Err(SyscallError::EINVAL);
    }
    if prot & PROT_EXEC != 0 {
        return Err(SyscallError::EPERM);
    }
    let pml4 = pml4_phys_of(pid)?;
    if addr.checked_add(len).map(|e| e > super::abi::USER_TOP).unwrap_or(true) {
        return Err(SyscallError::EFAULT);
    }
    let pages = (page_up(len) / PAGE) as usize;
    let hi = addr + pages as u64 * PAGE;
    let writable = prot & PROT_WRITE != 0;
    if writable {
        let spaces = ADDRESS_SPACES.lock();
        if let Some(space) = spaces.get(&pid) {
            let denied = space.regions.iter().any(|r| {
                r.start.as_u64() < hi
                    && addr < r.end_u64()
                    && r.file.as_ref().map_or(false, |f| f.shared && !f.fd_writable)
            });
            if denied {
                return Err(SyscallError::EACCES);
            }
        }
    }
    crate::kernel::memory::protect_user_range(pml4, addr, pages, writable)
        .map_err(|_| SyscallError::EFAULT)?;
    // Write permission may have been removed: other CPUs running this
    // process's threads must not keep writable TLB entries.
    crate::kernel::smp::shootdown_as(pml4.as_u64());
    let mut flags = ProtectionFlags::READ | ProtectionFlags::USER;
    if writable {
        flags |= ProtectionFlags::WRITE;
    }
    if let Some(space) = ADDRESS_SPACES.lock().get_mut(&pid) {
        space.reprotect_range(addr, hi, RegionType::Anonymous, ProtectionFlags::new(flags));
        space.reprotect_range(addr, hi, RegionType::MappedFile, ProtectionFlags::new(flags));
    }
    Ok(0)
}

/// `msync(addr, len, flags)` — write back the dirty pages of the MAP_SHARED file
/// mappings in the range. Always synchronous.
pub(super) fn sys_msync(pid: ProcessId, addr: u64, len: u64, _flags: u64) -> SyscallResult {
    if addr % PAGE != 0 {
        return Err(SyscallError::EINVAL);
    }
    let pml4 = pml4_phys_of(pid)?;
    let hi = addr.saturating_add(page_up(len));
    let mut result = Ok(0);
    for k in harvest_range(pid, pml4, addr, hi) {
        if let Err(e) = writeback_file(&k) {
            result = Err(e);
        }
    }
    flush_pending_writebacks();
    result
}

/// `madvise(addr, len, advice)` — see `SYS_MADVISE`.
pub(super) fn sys_madvise(pid: ProcessId, addr: u64, len: u64, advice: u64) -> SyscallResult {
    if addr == 0 || addr % PAGE != 0 || len == 0 {
        return Err(SyscallError::EINVAL);
    }
    let pml4 = pml4_phys_of(pid)?;
    let hi = addr.checked_add(page_up(len)).ok_or(SyscallError::EINVAL)?;
    if hi > super::abi::USER_TOP {
        return Err(SyscallError::EINVAL);
    }
    match advice {
        mikro_abi::MADV_NORMAL | mikro_abi::MADV_WILLNEED => Ok(0),
        mikro_abi::MADV_DONTNEED => {
            // Only mmap'd memory and the heap: their contents are re-creatable
            // (zero / file). Pieces of other regions are left alone.
            let spans: Vec<(u64, u64, bool)> = {
                let spaces = ADDRESS_SPACES.lock();
                let space = spaces.get(&pid).ok_or(SyscallError::ESRCH)?;
                space
                    .regions
                    .iter()
                    .filter(|r| matches!(r.region_type, RegionType::Anonymous | RegionType::Heap | RegionType::MappedFile))
                    .filter_map(|r| {
                        let (s, e) = (r.start.as_u64().max(addr), r.end_u64().min(hi));
                        (s < e).then(|| (s, e, r.region_type != RegionType::MappedFile))
                    })
                    .collect()
            };
            let keys = harvest_range(pid, pml4, addr, hi);
            for (s, e, anon) in spans {
                let pages = ((e - s) / PAGE) as usize;
                let _ = crate::kernel::memory::unmap_and_reclaim_user_range(pml4, s, pages);
                if anon && !crate::kernel::memory::install_demand_zero_range(pml4, s, pages) {
                    return Err(SyscallError::ENOMEM);
                }
            }
            for k in keys {
                let _ = writeback_file(&k);
            }
            Ok(0)
        }
        mikro_abi::MADV_PAGEOUT => {
            let pages = ((hi - addr) / PAGE) as usize;
            Ok(crate::kernel::memory::zram::pageout_range(pml4.as_u64(), addr, pages) as i64)
        }
        _ => Err(SyscallError::EINVAL),
    }
}

// ── Limits ───────────────────────────────────────────────────────────────────

/// `setrlimit(resource, value)` for the caller. Lowering is always allowed;
/// raising (or removing) a limit needs root.
pub(super) fn sys_setrlimit(pid: ProcessId, resource: u64, value: u64) -> SyscallResult {
    if resource != acct::RLIMIT_RSS && resource != acct::RLIMIT_AS {
        return Err(SyscallError::EINVAL);
    }
    if value != acct::RLIM_INFINITY && value < PAGE {
        return Err(SyscallError::EINVAL);
    }
    let pml4 = pml4_phys_of(pid)?.as_u64();
    acct::prepare(pml4);
    let cur = acct::get_limit(pml4, resource).unwrap_or(acct::RLIM_INFINITY);
    if value > cur && super::process_uid(pid) != 0 {
        return Err(SyscallError::EPERM);
    }
    acct::set_limit(pml4, resource, value);
    Ok(0)
}

/// `getrlimit(resource, out_ptr)` — store the caller's explicit limit.
pub(super) fn sys_getrlimit(pid: ProcessId, resource: u64, out_ptr: u64) -> SyscallResult {
    let pml4 = pml4_phys_of(pid)?.as_u64();
    acct::prepare(pml4);
    let v = acct::get_limit(pml4, resource).ok_or(SyscallError::EINVAL)?;
    copy_object_to_user(pid, out_ptr, &v)?;
    Ok(0)
}

// ── Statistics ───────────────────────────────────────────────────────────────

pub(super) fn sys_meminfo(pid: ProcessId, out_ptr: u64) -> SyscallResult {
    let (total, usable, _used, free) = crate::kernel::memory::phys_mem_summary();
    let (cached, dirty, ..) = pagecache::stats();
    let (zpages, zbytes, zouts, zins, _) = crate::kernel::memory::zram::stats();
    let (_, _, heap_used, _, _) = crate::kernel::memory::get_stats();
    let info = mikro_abi::MemInfo {
        total_ram: total,
        usable: usable * PAGE,
        free: free * PAGE,
        page_cache: cached * PAGE,
        page_cache_dirty: dirty * PAGE,
        zram_stored: zpages * PAGE,
        zram_compressed: zbytes,
        zram_swap_outs: zouts,
        zram_swap_ins: zins,
        oom_kills: crate::kernel::memory::oom::oom_kills(),
        kernel_heap_used: heap_used as u64,
        kernel_heap_total: crate::kernel::memory::allocator::HEAP_SIZE as u64,
    };
    copy_object_to_user(pid, out_ptr, &info)?;
    Ok(0)
}

/// `proc_meminfo(target, out_ptr)` — target 0 = self; another user's process
/// requires root.
pub(super) fn sys_proc_meminfo(pid: ProcessId, target: u64, out_ptr: u64) -> SyscallResult {
    let target = if target == 0 { pid } else { target as ProcessId };
    if target != pid {
        let me = super::process_uid(pid);
        if me != 0 && super::process_uid(target) != me {
            return Err(SyscallError::EPERM);
        }
    }
    let pml4 = pml4_phys_of(target)?;
    acct::prepare(pml4.as_u64());
    let rss = crate::kernel::memory::resident_pages(pml4);
    let e = acct::get(pml4.as_u64());
    let virt = ADDRESS_SPACES.lock().get(&target).map(|s| s.virtual_size()).unwrap_or(0);
    let lim_rss = e
        .map(|e| e.limit_rss.min(e.sandbox_limit))
        .unwrap_or(acct::RLIM_INFINITY);
    let info = mikro_abi::ProcMemInfo {
        pid: target as u64,
        rss: rss * PAGE,
        peak_rss: e.map(|e| e.peak.max(rss)).unwrap_or(rss) * PAGE,
        virt,
        swapped: e.map(|e| e.swapped).unwrap_or(0) * PAGE,
        limit_rss: lim_rss,
        limit_as: e.map(|e| e.as_limit_bytes()).unwrap_or(acct::RLIM_INFINITY),
        faults: e.map(|e| e.faults).unwrap_or(0),
    };
    copy_object_to_user(pid, out_ptr, &info)?;
    Ok(0)
}
