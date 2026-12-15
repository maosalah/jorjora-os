//! User page-fault resolution: demand-zero, anonymous VMA fill, copy-on-write,
//! memory-mapped file pages (via the page cache) and zram swap-in — with RSS
//! accounting / limits and a typed outcome so the trap handler can run the OOM
//! killer instead of treating "no frame" like a segfault.
//!
//! Two entry points:
//!  - [`handle_user_fault`]: a ring-3 fault. The interrupted context holds no
//!    kernel lock, so every lock is taken blocking.
//!  - [`kernel_prefault`]: the kernel is about to touch user memory (syscall
//!    copy-in/out validation, or a kernel-mode fault on a user address). The
//!    current CPU may already hold kernel locks, so every lock is taken with a
//!    bounded spin and the attempt fails (→ EFAULT / panic as before) rather than
//!    deadlocking.

use alloc::string::String;
use spin::{Mutex, MutexGuard};
use x86_64::structures::paging::{FrameAllocator, Page, PageTableFlags, PhysFrame, Size4KiB};
use x86_64::{PhysAddr, VirtAddr};

use super::protection::{RegionType, ADDRESS_SPACES};
use super::{
    acct, pagecache, zram, MEMORY_STATS, PHYSICAL_MEMORY_OFFSET,
    PTE_COW, PTE_DEMAND_ZERO, PTE_FILE, PTE_SHARED_FILE, PTE_SWAPPED, RUNTIME_FRAME_ALLOCATOR,
};
use core::sync::atomic::Ordering;

/// Result of trying to resolve a user page fault.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FaultOutcome {
    /// Mapped — retry the faulting instruction.
    Handled,
    /// Not a lazily-backed page: a genuine access violation.
    NotHandled,
    /// Legitimate fault, but no physical frame was available.
    OutOfMemory,
    /// Legitimate fault, but the address space is at its RSS limit.
    LimitExceeded,
}

const USER_TOP: u64 = 0x0000_8000_0000_0000;

/// Bounded spin for kernel-context locking: long enough to ride out another CPU
/// holding the lock for a reclaim pass, short enough that a self-deadlock still
/// ends (in EFAULT / the old panic).
const KERNEL_SPINS: u32 = 5_000_000;

fn lock_maybe<T>(m: &Mutex<T>, block: bool) -> Option<MutexGuard<'_, T>> {
    lock_spins(m, block, KERNEL_SPINS)
}

/// Like `lock_maybe` with a short bound — for locks whose holders never run long
/// (process table, VMA list): in kernel context a failure here almost always means
/// this CPU already holds the lock.
fn lock_short<T>(m: &Mutex<T>, block: bool) -> Option<MutexGuard<'_, T>> {
    lock_spins(m, block, 20_000)
}

fn lock_spins<T>(m: &Mutex<T>, block: bool, spins: u32) -> Option<MutexGuard<'_, T>> {
    if block {
        return Some(m.lock());
    }
    for _ in 0..spins {
        if let Some(g) = m.try_lock() {
            return Some(g);
        }
        core::hint::spin_loop();
    }
    None
}

#[inline]
fn phys_off() -> u64 {
    PHYSICAL_MEMORY_OFFSET.load(Ordering::SeqCst)
}

fn seed(pml4: PhysAddr) -> u64 {
    super::count_user_frames(pml4) as u64
}

/// Flags of the leaf for `va` (None if the page-table path doesn't exist).
fn peek(pml4: PhysAddr, va: u64, block: bool) -> Option<PageTableFlags> {
    let off = phys_off();
    let _g = lock_maybe(&*RUNTIME_FRAME_ALLOCATOR, block)?;
    let table = unsafe { super::page_table_from_phys_mut(off, pml4) };
    let page = Page::<Size4KiB>::containing_address(VirtAddr::new(va));
    super::user_leaf_entry_mut(table, page, off).ok().map(|l| l.flags())
}

fn flush_if_active(pml4: PhysAddr, va: u64) {
    if pml4 == x86_64::registers::control::Cr3::read().0.start_address() {
        x86_64::instructions::tlb::flush(VirtAddr::new(va));
    }
}

fn zero_frame(f: PhysFrame) {
    unsafe {
        core::ptr::write_bytes((phys_off() + f.start_address().as_u64()) as *mut u8, 0, 4096);
    }
}

const ANON_FLAGS: PageTableFlags = PageTableFlags::PRESENT
    .union(PageTableFlags::WRITABLE)
    .union(PageTableFlags::USER_ACCESSIBLE)
    .union(PageTableFlags::NO_EXECUTE);

// ── Memory pressure ─────────────────────────────────────────────────────────

/// Free-frame low watermark: below it, faults first try to reclaim (drop clean
/// page-cache pages, then compress cold anonymous pages into zram).
pub fn low_watermark() -> u64 {
    let (_, usable, _, _) = super::phys_mem_summary();
    (usable / 64).clamp(256, 8192)
}

/// Opportunistic reclaim when free memory is below the watermark. Call with no
/// lock held (user-fault context).
pub fn relieve_pressure() {
    use core::sync::atomic::AtomicU64;
    static LAST_TICK: AtomicU64 = AtomicU64::new(u64::MAX);
    let wm = low_watermark();
    if super::free_frame_count() >= wm {
        return;
    }
    // At most one opportunistic pass per timer tick (the OOM path reclaims
    // unconditionally); a full system must not pay a scan on every fault.
    let now = crate::kernel::interrupts::get_ticks();
    if LAST_TICK.swap(now, Ordering::Relaxed) == now {
        return;
    }
    pagecache::shrink(64);
    if super::free_frame_count() < wm {
        zram::reclaim(64);
    }
}

// ── Individual resolvers ────────────────────────────────────────────────────

/// Demand-zero marker (not present + `PTE_DEMAND_ZERO`): map a zeroed frame.
pub fn demand_zero(pml4: PhysAddr, va: u64, block: bool) -> FaultOutcome {
    let off = phys_off();
    if off == 0 || va == 0 || va >= USER_TOP {
        return FaultOutcome::NotHandled;
    }
    let Some(mut g) = lock_maybe(&*RUNTIME_FRAME_ALLOCATOR, block) else { return FaultOutcome::NotHandled };
    let Some(alloc) = g.as_mut() else { return FaultOutcome::NotHandled };
    let table = unsafe { super::page_table_from_phys_mut(off, pml4) };
    let page = Page::<Size4KiB>::containing_address(VirtAddr::new(va));
    let Ok(leaf) = super::user_leaf_entry_mut(table, page, off) else { return FaultOutcome::NotHandled };
    let f = leaf.flags();
    if f.contains(PageTableFlags::PRESENT) {
        return FaultOutcome::Handled; // raced with another fill
    }
    if !f.contains(PTE_DEMAND_ZERO) {
        return FaultOutcome::NotHandled;
    }
    if !acct::charge(pml4.as_u64(), false, || seed(pml4)) {
        return FaultOutcome::LimitExceeded;
    }
    let Some(frame) = alloc.allocate_frame() else {
        acct::uncharge(pml4.as_u64(), 1);
        return FaultOutcome::OutOfMemory;
    };
    zero_frame(frame);
    MEMORY_STATS.record_frame_allocation();
    leaf.set_frame(frame, ANON_FLAGS);
    super::note_frame_owner(frame.start_address().as_u64(), pml4.as_u64());
    x86_64::instructions::tlb::flush(VirtAddr::new(va));
    FaultOutcome::Handled
}

/// A not-present page inside a writable anonymous VMA with no marker (e.g. a
/// stack page whose marker was missed): map a zeroed frame, building the
/// page-table path if needed.
fn anon_fill(pml4: PhysAddr, va: u64) -> FaultOutcome {
    let off = phys_off();
    let mut g = RUNTIME_FRAME_ALLOCATOR.lock();
    let Some(alloc) = g.as_mut() else { return FaultOutcome::NotHandled };
    let table = unsafe { super::page_table_from_phys_mut(off, pml4) };
    let page = Page::<Size4KiB>::containing_address(VirtAddr::new(va));
    if let Err(e) = super::ensure_private_user_page_path(table, page, off, alloc) {
        return match e {
            super::MapError::FrameAllocationFailed => FaultOutcome::OutOfMemory,
            _ => FaultOutcome::NotHandled,
        };
    }
    let Ok(leaf) = super::user_leaf_entry_mut(table, page, off) else { return FaultOutcome::NotHandled };
    let f = leaf.flags();
    if f.contains(PageTableFlags::PRESENT) {
        return FaultOutcome::Handled;
    }
    if f.contains(PTE_SWAPPED) {
        return FaultOutcome::NotHandled; // handled by swap_in, never zero over it
    }
    if !acct::charge(pml4.as_u64(), false, || seed(pml4)) {
        return FaultOutcome::LimitExceeded;
    }
    let Some(frame) = alloc.allocate_frame() else {
        acct::uncharge(pml4.as_u64(), 1);
        return FaultOutcome::OutOfMemory;
    };
    zero_frame(frame);
    MEMORY_STATS.record_frame_allocation();
    leaf.set_frame(frame, ANON_FLAGS);
    super::note_frame_owner(frame.start_address().as_u64(), pml4.as_u64());
    x86_64::instructions::tlb::flush(VirtAddr::new(va));
    FaultOutcome::Handled
}

/// Copy-on-write break for a USER write to a present, read-only `PTE_COW` page.
/// The caller has already checked that the VMA (if any) allows writing.
pub fn cow(pml4: PhysAddr, va: u64, block: bool) -> FaultOutcome {
    let off = phys_off();
    if off == 0 || va == 0 || va >= USER_TOP {
        return FaultOutcome::NotHandled;
    }
    let Some(mut g) = lock_maybe(&*RUNTIME_FRAME_ALLOCATOR, block) else { return FaultOutcome::NotHandled };
    let Some(alloc) = g.as_mut() else { return FaultOutcome::NotHandled };
    let table = unsafe { super::page_table_from_phys_mut(off, pml4) };
    let page = Page::<Size4KiB>::containing_address(VirtAddr::new(va));
    let Ok(leaf) = super::user_leaf_entry_mut(table, page, off) else { return FaultOutcome::NotHandled };
    let flags = leaf.flags();
    if !flags.contains(PageTableFlags::PRESENT) || !flags.contains(PTE_COW) {
        return FaultOutcome::NotHandled;
    }
    if flags.contains(PageTableFlags::WRITABLE) {
        return FaultOutcome::Handled;
    }
    let old = leaf.addr();
    let new_flags = (flags | PageTableFlags::WRITABLE) & !(PTE_COW | PTE_FILE | PTE_SHARED_FILE);
    acct::note_fault(pml4.as_u64());
    // Sole owner (every other sharer already broke away / exited): no copy needed.
    if !flags.contains(PTE_FILE) && super::frame_refcount(old.as_u64()) == 1 {
        leaf.set_frame(PhysFrame::containing_address(old), new_flags);
        super::note_frame_owner(old.as_u64(), pml4.as_u64());
        flush_if_active(pml4, va);
        return FaultOutcome::Handled;
    }
    let Some(new_frame) = alloc.allocate_frame() else { return FaultOutcome::OutOfMemory };
    MEMORY_STATS.record_frame_allocation();
    unsafe {
        core::ptr::copy_nonoverlapping(
            (off + old.as_u64()) as *const u8,
            (off + new_frame.start_address().as_u64()) as *mut u8,
            4096,
        );
    }
    leaf.set_frame(new_frame, new_flags);
    flush_if_active(pml4, va);
    // Other CPUs running threads of this process may still map the old
    // (shared) frame read-only: flush them before the frame can be freed or
    // keep being read as if it were this process's copy.
    crate::kernel::smp::shootdown_as(pml4.as_u64());
    // Drop this AS's reference to the shared original (frees it iff we were last).
    alloc.deallocate_frame(PhysFrame::containing_address(old));
    FaultOutcome::Handled
}

/// zram swap marker: bring the page back.
pub fn swap_in(pml4: PhysAddr, va: u64, block: bool) -> FaultOutcome {
    let off = phys_off();
    let Some(mut g) = lock_maybe(&*RUNTIME_FRAME_ALLOCATOR, block) else { return FaultOutcome::NotHandled };
    let Some(alloc) = g.as_mut() else { return FaultOutcome::NotHandled };
    let table = unsafe { super::page_table_from_phys_mut(off, pml4) };
    let page = Page::<Size4KiB>::containing_address(VirtAddr::new(va));
    let Ok(leaf) = super::user_leaf_entry_mut(table, page, off) else { return FaultOutcome::NotHandled };
    let f = leaf.flags();
    if f.contains(PageTableFlags::PRESENT) {
        return FaultOutcome::Handled;
    }
    if !f.contains(PTE_SWAPPED) {
        return FaultOutcome::NotHandled;
    }
    let slot = (leaf.addr().as_u64() >> 12) as u32;
    let Some(frame) = alloc.allocate_frame() else { return FaultOutcome::OutOfMemory };
    let dst = unsafe { core::slice::from_raw_parts_mut((off + frame.start_address().as_u64()) as *mut u8, 4096) };
    match zram::swap_in(slot, dst) {
        zram::SwapIn::Decompressed => {
            MEMORY_STATS.record_frame_allocation();
            leaf.set_frame(frame, zram::restore_flags(f));
            super::note_frame_owner(frame.start_address().as_u64(), pml4.as_u64());
        }
        zram::SwapIn::Restore(orig) => {
            // Swap-out of this page had not committed yet: its frame still holds
            // the data. Map it back and release the frame we just took.
            alloc.deallocate_frame(frame);
            leaf.set_frame(PhysFrame::containing_address(PhysAddr::new(orig)), zram::restore_flags(f));
        }
        zram::SwapIn::Failed => {
            alloc.deallocate_frame(frame);
            crate::serial_println!("[zram] swap-in of slot {} failed (va {:#x}) — page lost", slot, va);
            leaf.set_unused();
            acct::swapped_delta(pml4.as_u64(), -1);
            return FaultOutcome::NotHandled;
        }
    }
    acct::add_resident(pml4.as_u64(), 1);
    acct::swapped_delta(pml4.as_u64(), -1);
    flush_if_active(pml4, va);
    FaultOutcome::Handled
}

/// What the VMA list says about a faulting address.
struct RegionInfo {
    start: u64,
    writable: bool,
    user: bool,
    region_type: RegionType,
    /// (page-cache key, file offset of `start`, MAP_SHARED)
    file: Option<(String, u64, bool)>,
}

fn region_info(pml4: PhysAddr, va: u64, block: bool) -> Option<RegionInfo> {
    // PROCESS_MANAGER is a `TrackedMutex` (owner-tracking): same bounded try-spin.
    let pid = {
        let pm_lock = &crate::kernel::process::PROCESS_MANAGER;
        let guard = if block {
            Some(pm_lock.lock())
        } else {
            (0..20_000u32).find_map(|_| {
                let g = pm_lock.try_lock();
                if g.is_none() {
                    core::hint::spin_loop();
                }
                g
            })
        };
        guard?.pid_for_page_table(pml4.as_u64())?
    };
    let spaces = lock_short(&*ADDRESS_SPACES, block)?;
    let r = spaces.get(&pid)?.find_region(VirtAddr::new(va))?;
    Some(RegionInfo {
        start: r.start.as_u64(),
        writable: r.protection.is_writable(),
        user: r.protection.is_user(),
        region_type: r.region_type,
        file: r.file.as_ref().map(|f| (f.key.clone(), f.offset, f.shared)),
    })
}

/// A not-present page in a file-backed VMA: map the page-cache frame.
fn file_fault(pml4: PhysAddr, va: u64, write: bool, r: &RegionInfo, block: bool) -> FaultOutcome {
    let Some((key, foff, shared)) = &r.file else { return FaultOutcome::NotHandled };
    if write && !r.writable {
        return FaultOutcome::NotHandled;
    }
    let page_va = va & !0xfff;
    let idx = (foff + (page_va - r.start)) / 4096;
    // Past end of file: SIGBUS semantics (the caller segfaults the process).
    match pagecache::file_len(key, block) {
        Ok(len) if (idx as usize).saturating_mul(4096) < len => {}
        _ => return FaultOutcome::NotHandled,
    }
    let frame = match pagecache::get_page(key, idx, block) {
        Ok(f) => f,
        Err(pagecache::CacheError::NoMemory) => return FaultOutcome::OutOfMemory,
        Err(_) => return FaultOutcome::NotHandled,
    };
    let off = phys_off();
    let pf = PhysFrame::containing_address(PhysAddr::new(frame));
    let Some(mut g) = lock_maybe(&*RUNTIME_FRAME_ALLOCATOR, block) else {
        // Can't map: give the mapping reference back. The cache still holds its
        // own reference (a page with an extra reference is never evicted), so
        // this lock-free decrement cannot reach zero.
        super::frame_decref(frame);
        return FaultOutcome::NotHandled;
    };
    let Some(alloc) = g.as_mut() else { return FaultOutcome::NotHandled };
    let table = unsafe { super::page_table_from_phys_mut(off, pml4) };
    let page = Page::<Size4KiB>::containing_address(VirtAddr::new(page_va));
    if let Err(e) = super::ensure_private_user_page_path(table, page, off, alloc) {
        alloc.deallocate_frame(pf);
        return match e {
            super::MapError::FrameAllocationFailed => FaultOutcome::OutOfMemory,
            _ => FaultOutcome::NotHandled,
        };
    }
    let Ok(leaf) = super::user_leaf_entry_mut(table, page, off) else {
        alloc.deallocate_frame(pf);
        return FaultOutcome::NotHandled;
    };
    if leaf.flags().contains(PageTableFlags::PRESENT) {
        alloc.deallocate_frame(pf); // raced: someone mapped it already
        return FaultOutcome::Handled;
    }
    if !leaf.is_unused() {
        alloc.deallocate_frame(pf); // a marker we don't own here
        return FaultOutcome::NotHandled;
    }
    if !acct::charge(pml4.as_u64(), false, || seed(pml4)) {
        alloc.deallocate_frame(pf);
        return FaultOutcome::LimitExceeded;
    }
    let mut flags = PageTableFlags::PRESENT | PageTableFlags::USER_ACCESSIBLE | PageTableFlags::NO_EXECUTE | PTE_FILE;
    if *shared {
        flags |= PTE_SHARED_FILE;
        if r.writable {
            flags |= PageTableFlags::WRITABLE;
        }
    } else if r.writable {
        flags |= PTE_COW; // first write takes a private copy
    }
    leaf.set_frame(pf, flags);
    flush_if_active(pml4, page_va);
    FaultOutcome::Handled
}

// ── Entry points ────────────────────────────────────────────────────────────

/// Run `f` on a 16-byte-aligned stack. The `x86-interrupt` page-fault entry (it
/// has an error code) can arrive with the stack 8 bytes off the SysV alignment
/// the compiler assumes, which breaks any code with 16-byte-aligned locals (u128
/// / SSE spills — caught by debug UB checks as a `ud2` inside `memcmp`). The
/// resolvers walk BTreeMaps and format log lines, so the trap handler calls them
/// through this.
#[cfg(target_arch = "aarch64")]
pub fn with_aligned_stack(f: &mut dyn FnMut()) {
    // aarch64 exception entry keeps SP 16-byte aligned (vectors.s).
    f()
}

#[cfg(target_arch = "x86_64")]
pub fn with_aligned_stack(f: &mut dyn FnMut()) {
    extern "C" fn tramp(p: *mut &mut dyn FnMut()) {
        unsafe { (*p)() }
    }
    let mut fref: &mut dyn FnMut() = f;
    let p: *mut &mut dyn FnMut() = &mut fref;
    unsafe {
        core::arch::asm!(
            "mov r12, rsp",
            "and rsp, -16",
            "call {t}",
            "mov rsp, r12",
            t = sym tramp,
            in("rdi") p,
            out("r12") _,
            clobber_abi("C"),
        );
    }
}

fn resolve(pml4: PhysAddr, va: u64, write: bool, present: bool, block: bool) -> FaultOutcome {
    if va == 0 || va >= USER_TOP || phys_off() == 0 {
        return FaultOutcome::NotHandled;
    }
    if present {
        if !write {
            return FaultOutcome::NotHandled;
        }
        match peek(pml4, va, block) {
            Some(f) if f.contains(PageTableFlags::PRESENT) && f.contains(PTE_COW) => {}
            Some(f) if f.contains(PageTableFlags::PRESENT) && f.contains(PageTableFlags::WRITABLE) => {
                return FaultOutcome::Handled; // stale TLB after a concurrent COW break
            }
            _ => return FaultOutcome::NotHandled,
        }
        // A COW page in a VMA that is (now) read-only must not become writable.
        match region_info(pml4, va, block) {
            Some(r) if !r.writable => return FaultOutcome::NotHandled,
            None if !block => return FaultOutcome::NotHandled, // couldn't check
            _ => {}
        }
        return cow(pml4, va, block);
    }
    let f = peek(pml4, va, block);
    if let Some(f) = f {
        if f.contains(PageTableFlags::PRESENT) {
            return FaultOutcome::Handled; // resolved meanwhile
        }
        if f.contains(PTE_SWAPPED) {
            return swap_in(pml4, va, block);
        }
        if f.contains(PTE_DEMAND_ZERO) {
            return demand_zero(pml4, va, block);
        }
    }
    let Some(r) = region_info(pml4, va, block) else { return FaultOutcome::NotHandled };
    if r.file.is_some() {
        return file_fault(pml4, va, write, &r, block);
    }
    if !r.writable || !r.user {
        return FaultOutcome::NotHandled;
    }
    match r.region_type {
        RegionType::Stack | RegionType::Heap | RegionType::Data | RegionType::Anonymous if block => anon_fill(pml4, va),
        _ => FaultOutcome::NotHandled,
    }
}

/// Resolve a ring-3 page fault. `present` = the PTE was present (protection
/// fault); `write` = the access was a write.
pub fn handle_user_fault(pml4: PhysAddr, va: u64, write: bool, present: bool) -> FaultOutcome {
    if va == 0 || va >= USER_TOP {
        return FaultOutcome::NotHandled;
    }
    acct::prepare(pml4.as_u64());
    relieve_pressure();
    resolve(pml4, va, write, present, true)
}

/// Make the user page at `va` accessible for a kernel access (syscall copy or a
/// kernel-mode fault). Never blocks indefinitely; false if the page could not be
/// made present (caller reports EFAULT, or panics for a real kernel fault).
pub fn kernel_prefault(pml4: PhysAddr, va: u64, write: bool) -> bool {
    let present = match peek(pml4, va, false) {
        Some(f) if f.contains(PageTableFlags::PRESENT) => {
            if !write || f.contains(PageTableFlags::WRITABLE) {
                return true;
            }
            true
        }
        _ => false,
    };
    resolve(pml4, va, write, present, false) == FaultOutcome::Handled
}
