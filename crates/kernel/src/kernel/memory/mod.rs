//! Memory Management
//! 
//! Memory management with paging and dynamic allocation support

pub mod allocator;
pub mod protection;
pub mod acct;
pub mod pagecache;
pub mod zram;
pub mod oom;
mod fault;

pub use fault::{handle_user_fault, kernel_prefault, with_aligned_stack, FaultOutcome};

use x86_64::{
    structures::paging::{
        page_table::PageTableEntry,
        PageTable, OffsetPageTable, Page, PhysFrame, Mapper, Size4KiB,
        FrameAllocator, PageTableFlags,
    },
    VirtAddr, PhysAddr,
};
use bootloader::bootinfo::{MemoryMap, MemoryRegionType};
use spin::Mutex;
use lazy_static::lazy_static;
use alloc::vec::Vec;
use core::sync::atomic::{AtomicU64, AtomicUsize, Ordering};

/// Memory statistics
pub struct MemoryStats {
    /// Total allocations
    pub allocations: AtomicU64,
    /// Total deallocations
    pub deallocations: AtomicU64,
    /// Current allocated bytes
    pub allocated_bytes: AtomicUsize,
    /// Peak allocated bytes
    pub peak_bytes: AtomicUsize,
    /// Total physical frames allocated
    pub frames_allocated: AtomicU64,
}

impl MemoryStats {
    pub const fn new() -> Self {
        MemoryStats {
            allocations: AtomicU64::new(0),
            deallocations: AtomicU64::new(0),
            allocated_bytes: AtomicUsize::new(0),
            peak_bytes: AtomicUsize::new(0),
            frames_allocated: AtomicU64::new(0),
        }
    }

    pub fn record_allocation(&self, size: usize) {
        self.allocations.fetch_add(1, Ordering::SeqCst);
        let new_total = self.allocated_bytes.fetch_add(size, Ordering::SeqCst) + size;
        
        // Update peak if necessary
        let mut peak = self.peak_bytes.load(Ordering::SeqCst);
        while new_total > peak {
            match self.peak_bytes.compare_exchange_weak(peak, new_total, Ordering::SeqCst, Ordering::SeqCst) {
                Ok(_) => break,
                Err(p) => peak = p,
            }
        }
    }

    pub fn record_deallocation(&self, size: usize) {
        self.deallocations.fetch_add(1, Ordering::SeqCst);
        // Saturate at zero: a double-count or a free of bytes never recorded must
        // not wrap the counter to a huge value (which would make `allocated_bytes`
        // — and the free-memory figure derived from it — nonsense).
        let _ = self.allocated_bytes.fetch_update(
            Ordering::SeqCst,
            Ordering::SeqCst,
            |v| Some(v.saturating_sub(size)),
        );
    }

    pub fn record_frame_allocation(&self) {
        self.frames_allocated.fetch_add(1, Ordering::SeqCst);
    }

    /// Record a reclaimed frame — keeps `frames_allocated` a NET live-frame count
    /// (so reclaim shows up in sysinfo), saturating at zero.
    pub fn record_frame_free(&self) {
        let _ = self
            .frames_allocated
            .fetch_update(Ordering::SeqCst, Ordering::SeqCst, |v| Some(v.saturating_sub(1)));
    }
}

lazy_static! {
    /// Global memory statistics
    pub static ref MEMORY_STATS: MemoryStats = MemoryStats::new();
    static ref RUNTIME_FRAME_ALLOCATOR: Mutex<Option<BootInfoFrameAllocator>> = Mutex::new(None);
}

static PHYSICAL_MEMORY_OFFSET: AtomicU64 = AtomicU64::new(0);

// ── User-leaf PTE software-bit conventions ──────────────────────────────────
// PRESENT leaves:
/// Copy-on-write: frame shared read-only; a permitted write takes a private copy.
pub(crate) const PTE_COW: PageTableFlags = PageTableFlags::BIT_10;
/// The frame belongs to the page cache (memory-mapped file page).
pub(crate) const PTE_FILE: PageTableFlags = PageTableFlags::BIT_11;
/// With `PTE_FILE`: a MAP_SHARED page (writes go to the cache, written back).
pub(crate) const PTE_SHARED_FILE: PageTableFlags = PageTableFlags::BIT_52;
// NOT-present leaves:
/// Demand-zero marker (lazy BSS / heap / stack / anonymous mmap).
pub(crate) const PTE_DEMAND_ZERO: PageTableFlags = PageTableFlags::BIT_9;
/// zram swap marker; the slot index is stored in the address field.
pub(crate) const PTE_SWAPPED: PageTableFlags = PageTableFlags::BIT_52;
/// With `PTE_SWAPPED`: restore the page read-only.
pub(crate) const PTE_SWAP_RO: PageTableFlags = PageTableFlags::BIT_53;
static KERNEL_PML4_PHYS: AtomicU64 = AtomicU64::new(0);
const USER_VADDR_TOP: u64 = 0x0000_8000_0000_0000;
/// Physical frame reserved for the SMP AP boot trampoline (must match
/// `kernel::smp::AP_TRAMPOLINE_ADDR`). Never allocated as general RAM.
const AP_TRAMPOLINE_FRAME: u64 = 0x8000;

/// Get memory statistics
pub fn get_stats() -> (u64, u64, usize, usize, u64) {
    (
        MEMORY_STATS.allocations.load(Ordering::SeqCst),
        MEMORY_STATS.deallocations.load(Ordering::SeqCst),
        MEMORY_STATS.allocated_bytes.load(Ordering::SeqCst),
        MEMORY_STATS.peak_bytes.load(Ordering::SeqCst),
        MEMORY_STATS.frames_allocated.load(Ordering::SeqCst),
    )
}

/// تهيئة جدول الصفحات
/// 
/// # السلامة
/// يجب استدعاء هذه الدالة مرة واحدة فقط ويجب أن يكون الإزاحة صحيحاً
pub unsafe fn init(physical_memory_offset: VirtAddr) -> OffsetPageTable<'static> {
    BOOT_PHYS_OFFSET.store(physical_memory_offset.as_u64(), Ordering::SeqCst);
    let level_4_table = active_level_4_table(physical_memory_offset);
    OffsetPageTable::new(level_4_table, physical_memory_offset)
}

/// الحصول على جدول المستوى الرابع النشط
unsafe fn active_level_4_table(physical_memory_offset: VirtAddr) -> &'static mut PageTable {
    use x86_64::registers::control::Cr3;

    let (level_4_table_frame, _) = Cr3::read();

    let phys = level_4_table_frame.start_address();
    let virt = physical_memory_offset + phys.as_u64();
    let page_table_ptr: *mut PageTable = virt.as_mut_ptr();

    &mut *page_table_ptr
}

/// Frame metadata (A-7). One bit per frame in the free bitmap, one `AtomicU32`
/// refcount and one `AtomicU32` owner tag per frame. The arrays are sized at boot
/// from the HIGHEST usable physical address in the memory map (so RAM that QEMU
/// places above 4 GiB with `-m 4G` is tracked, refcounted and recycled like any
/// other frame) and carved out of usable RAM itself — reached through the
/// bootloader's physical-memory window — before the first frame is handed out.
/// The old fixed `static` arrays covered only the first 4 GiB of physical address
/// space; frames above it were handed out with no refcount and leaked on free.
///
/// All three arrays are written only through atomics, so `&'static` slices into
/// them are sound once published. Before `BootInfoFrameAllocator::init` runs they
/// are empty and every accessor degrades to "untracked".
static META_NFRAMES: AtomicUsize = AtomicUsize::new(0);
static META_BITMAP: core::sync::atomic::AtomicPtr<AtomicU64> =
    core::sync::atomic::AtomicPtr::new(core::ptr::null_mut());
static META_REFCOUNT: core::sync::atomic::AtomicPtr<core::sync::atomic::AtomicU32> =
    core::sync::atomic::AtomicPtr::new(core::ptr::null_mut());
static META_OWNER: core::sync::atomic::AtomicPtr<core::sync::atomic::AtomicU32> =
    core::sync::atomic::AtomicPtr::new(core::ptr::null_mut());
/// Physical range `[lo, hi)` holding the metadata arrays — never allocated or freed.
static META_LO: AtomicU64 = AtomicU64::new(0);
static META_HI: AtomicU64 = AtomicU64::new(0);
/// Physical-memory window offset captured by [`init`] (needed by the frame
/// allocator before `install_runtime_manager` publishes PHYSICAL_MEMORY_OFFSET).
static BOOT_PHYS_OFFSET: AtomicU64 = AtomicU64::new(0);

/// System-wide physical memory figures (bytes / frames), fixed at boot except
/// `FRAMES_IN_USE`, which the allocator maintains exactly (allocations minus
/// frames actually returned to the pool).
static TOTAL_RAM_BYTES: AtomicU64 = AtomicU64::new(0);
static USABLE_FRAMES: AtomicU64 = AtomicU64::new(0);
static META_FRAMES: AtomicU64 = AtomicU64::new(0);
static FRAMES_IN_USE: AtomicU64 = AtomicU64::new(0);

#[inline]
fn meta_nframes() -> usize {
    META_NFRAMES.load(Ordering::Acquire)
}

#[inline]
fn meta_words() -> usize {
    (meta_nframes() + 63) / 64
}

#[inline]
fn bitmap_word(w: usize) -> Option<&'static AtomicU64> {
    if w >= meta_words() {
        return None;
    }
    let p = META_BITMAP.load(Ordering::Acquire);
    if p.is_null() {
        return None;
    }
    Some(unsafe { &*p.add(w) })
}

#[inline]
fn refcount_slot(idx: usize) -> Option<&'static core::sync::atomic::AtomicU32> {
    if idx >= meta_nframes() {
        return None;
    }
    let p = META_REFCOUNT.load(Ordering::Acquire);
    if p.is_null() {
        return None;
    }
    Some(unsafe { &*p.add(idx) })
}

#[inline]
fn owner_slot(idx: usize) -> Option<&'static core::sync::atomic::AtomicU32> {
    if idx >= meta_nframes() {
        return None;
    }
    let p = META_OWNER.load(Ordering::Acquire);
    if p.is_null() {
        return None;
    }
    Some(unsafe { &*p.add(idx) })
}

/// Physical memory summary: (total RAM bytes, usable frames, frames in use,
/// free frames). "Usable" excludes the frame-metadata carve-out.
pub fn phys_mem_summary() -> (u64, u64, u64, u64) {
    let usable = USABLE_FRAMES
        .load(Ordering::Relaxed)
        .saturating_sub(META_FRAMES.load(Ordering::Relaxed));
    let used = FRAMES_IN_USE.load(Ordering::Relaxed);
    (TOTAL_RAM_BYTES.load(Ordering::Relaxed), usable, used, usable.saturating_sub(used))
}

/// Free physical frames right now (allocator view).
pub fn free_frame_count() -> u64 {
    phys_mem_summary().3
}

/// DIAGNOSTIC (corruption hunt): per-frame owning address space — the PML4 frame
/// number (CR3 >> 12) of the process a demand-faulted user frame was mapped into;
/// 0 = none/untracked. Set when try_demand_zero / vma_zero_fill maps a private
/// frame, cleared when it's freed. If a process's reclaim frees a leaf still owned
/// by a DIFFERENT address space, that frame was mapped into two processes at once.
/// Tag a freshly demand-faulted frame with its owning address space, alarming if
/// it was already owned by a different live one (a double-map alias).
fn note_frame_owner(frame_addr: u64, pml4_phys: u64) {
    let Some(slot) = owner_slot((frame_addr / 4096) as usize) else { return };
    let as_id = (pml4_phys / 4096) as u32;
    let prev = slot.swap(as_id, Ordering::Relaxed);
    if prev != 0 && prev != as_id {
        crate::serial_println!(
            "[mem] ALIAS(map): frame {:#x} was owned by AS#{} now mapped into AS#{} — double-mapped!",
            frame_addr, prev, as_id
        );
    }
}

/// R5 — true per-frame reference counts. A frame handed out by `allocate_frame`
/// starts at refcount 1; [`frame_incref`] bumps it when the *same* physical frame
/// is shared by more than one mapping (COW fork, page-cache pages, swap); the
/// `deallocate_frame` path decrements and only returns the frame to the free pool
/// when the count reaches 0. Covers every usable frame (A-7).
#[inline]
fn frame_set_refcount(addr: u64, n: u32) {
    if let Some(slot) = refcount_slot((addr / 4096) as usize) {
        slot.store(n, Ordering::Relaxed);
    }
}

/// Add a reference to a physical frame (a shared / COW mapping now points at it).
/// Returns the new count. Atomic, so safe without the allocator lock as long as
/// the caller already holds a reference (the count cannot concurrently hit 0).
pub fn frame_incref(addr: u64) -> u32 {
    match refcount_slot((addr / 4096) as usize) {
        Some(slot) => slot.fetch_add(1, Ordering::Relaxed) + 1,
        None => 0,
    }
}

/// Drop one reference. Returns the remaining count (0 ⇒ caller frees the frame).
/// Saturates at 0 (a decref of an already-zero frame returns 0). A lock-free CAS
/// loop: a true atomic read-modify-write, so a concurrent incref is never lost.
fn frame_decref(addr: u64) -> u32 {
    let Some(slot) = refcount_slot((addr / 4096) as usize) else { return 0 };
    let mut cur = slot.load(Ordering::Relaxed);
    loop {
        if cur == 0 {
            return 0; // already at zero — saturate, never wrap to u32::MAX
        }
        match slot.compare_exchange_weak(cur, cur - 1, Ordering::Relaxed, Ordering::Relaxed) {
            Ok(_) => return cur - 1,
            Err(observed) => cur = observed,
        }
    }
}

/// Current reference count of a physical frame (COW decisions / diagnostics).
pub fn frame_refcount(addr: u64) -> u32 {
    refcount_slot((addr / 4096) as usize)
        .map(|s| s.load(Ordering::Relaxed))
        .unwrap_or(0)
}

pub struct BootInfoFrameAllocator {
    memory_map: &'static MemoryMap,
    // Persistent cursor: the usable region we're handing frames out of, and the
    // next candidate physical address within it. Advancing this in place makes
    // `allocate_frame` O(1) amortized.
    region_idx: usize,
    next_addr: u64,
    // Count of frames currently marked free in the bitmap, and a rotating word
    // cursor so the reuse scan resumes near the last find instead of from 0.
    free_count: usize,
    scan_word: usize,
}

/// True for memory-map region kinds that are real RAM (counted in "total RAM").
fn region_is_ram(t: MemoryRegionType) -> bool {
    matches!(
        t,
        MemoryRegionType::Usable
            | MemoryRegionType::InUse
            | MemoryRegionType::AcpiReclaimable
            | MemoryRegionType::Kernel
            | MemoryRegionType::KernelStack
            | MemoryRegionType::PageTable
            | MemoryRegionType::Bootloader
            | MemoryRegionType::FrameZero
            | MemoryRegionType::BootInfo
            | MemoryRegionType::Package
    )
}

impl BootInfoFrameAllocator {
    /// تهيئة المخصص
    ///
    /// Sizes and carves the per-frame metadata (free bitmap, refcounts, owner
    /// tags) for EVERY usable frame in the memory map — including RAM above
    /// 4 GiB (A-7). Requires [`init`] to have run first (it records the
    /// physical-memory window the metadata is reached through).
    ///
    /// # السلامة
    /// يجب أن تكون خريطة الذاكرة صالحة
    pub unsafe fn init(memory_map: &'static MemoryMap) -> Self {
        let phys_off = BOOT_PHYS_OFFSET.load(Ordering::SeqCst);
        assert!(phys_off != 0, "memory::init must run before BootInfoFrameAllocator::init");

        let mut max_end = 0u64;
        let mut usable_frames = 0u64;
        let mut total_ram = 0u64;
        for r in memory_map.iter() {
            let (s, e) = (r.range.start_addr(), r.range.end_addr());
            if region_is_ram(r.region_type) {
                total_ram += e.saturating_sub(s);
            }
            if r.region_type == MemoryRegionType::Usable {
                max_end = max_end.max(e);
                usable_frames += e.saturating_sub((s + 0xfff) & !0xfff) / 4096;
            }
        }
        let nframes = (max_end / 4096) as usize;
        let words = (nframes + 63) / 64;
        // Layout: [bitmap words (u64)] [refcounts (u32)] [owners (u32)].
        let bitmap_bytes = (words * 8) as u64;
        let rc_bytes = (nframes * 4) as u64;
        let need = (bitmap_bytes + 2 * rc_bytes + 0xfff) & !0xfff;

        // Carve from the first usable region above 1 MiB that fits (keeps the
        // low-memory / AP-trampoline frames untouched).
        let mut base = 0u64;
        for r in memory_map.iter() {
            if r.region_type != MemoryRegionType::Usable {
                continue;
            }
            let s = (r.range.start_addr().max(0x10_0000) + 0xfff) & !0xfff;
            let e = r.range.end_addr();
            if s + need <= e {
                base = s;
                break;
            }
        }
        assert!(base != 0, "no usable region large enough for frame metadata");
        let virt = (phys_off + base) as *mut u8;
        core::ptr::write_bytes(virt, 0, need as usize);
        META_BITMAP.store(virt as *mut AtomicU64, Ordering::Release);
        META_REFCOUNT.store(
            virt.add(bitmap_bytes as usize) as *mut core::sync::atomic::AtomicU32,
            Ordering::Release,
        );
        META_OWNER.store(
            virt.add((bitmap_bytes + rc_bytes) as usize) as *mut core::sync::atomic::AtomicU32,
            Ordering::Release,
        );
        META_LO.store(base, Ordering::SeqCst);
        META_HI.store(base + need, Ordering::SeqCst);
        META_NFRAMES.store(nframes, Ordering::Release);

        TOTAL_RAM_BYTES.store(total_ram, Ordering::Relaxed);
        USABLE_FRAMES.store(usable_frames, Ordering::Relaxed);
        META_FRAMES.store(need / 4096, Ordering::Relaxed);
        FRAMES_IN_USE.store(0, Ordering::Relaxed);

        crate::serial_println!(
            "[mem] frame allocator: {} MiB RAM, {} usable frames, top {:#x}, metadata {} KiB at {:#x}",
            total_ram >> 20,
            usable_frames,
            max_end,
            need >> 10,
            base
        );

        BootInfoFrameAllocator {
            memory_map,
            region_idx: 0,
            next_addr: 0,
            free_count: 0,
            scan_word: 0,
        }
    }

    /// True if `addr` falls inside a USABLE RAM region of the memory map (i.e. a
    /// frame the allocator may legitimately hand out). Device MMIO (framebuffer),
    /// reserved, ACPI, kernel-occupied ranges and the frame-metadata carve-out are
    /// NOT usable.
    fn is_usable_ram(&self, addr: u64) -> bool {
        if addr >= META_LO.load(Ordering::Relaxed) && addr < META_HI.load(Ordering::Relaxed) {
            return false;
        }
        self.memory_map.iter().any(|r| {
            r.region_type == MemoryRegionType::Usable
                && addr >= r.range.start_addr()
                && addr < r.range.end_addr()
        })
    }

    /// Drop one reference to `frame`; return it to the free pool at the last one.
    ///
    /// HARDENING — two guards turn a latent kernel-memory-corruption bug into a
    /// safe no-op (a bad free hands the same physical RAM to two owners):
    ///  1. VALIDATE: only recycle frames that lie in a usable RAM region.
    ///  2. DEDUP: reject a frame whose free bit is already set (double free).
    pub fn deallocate_frame(&mut self, frame: PhysFrame) {
        use core::sync::atomic::AtomicU64;
        static INVALID_FREES: AtomicU64 = AtomicU64::new(0);
        static DOUBLE_FREES: AtomicU64 = AtomicU64::new(0);

        let addr = frame.start_address().as_u64();
        if !self.is_usable_ram(addr) {
            let n = INVALID_FREES.fetch_add(1, Ordering::Relaxed) + 1;
            if n <= 4 || n % 256 == 0 {
                crate::serial_println!("[mem] WARN: rejected free of non-RAM frame {:#x} (invalid_frees={})", addr, n);
            }
            return;
        }
        let idx = (addr / 4096) as usize;
        let (w, bit) = (idx / 64, idx % 64);
        let Some(word) = bitmap_word(w) else {
            // Unreachable once metadata covers every usable frame (A-7).
            return;
        };
        let mask = 1u64 << bit;
        let cur = word.load(Ordering::Relaxed);
        if cur & mask != 0 {
            let n = DOUBLE_FREES.fetch_add(1, Ordering::Relaxed) + 1;
            if n <= 4 || n % 256 == 0 {
                crate::serial_println!("[mem] WARN: rejected DOUBLE free of frame {:#x} (double_frees={})", addr, n);
            }
            return;
        }
        // Refcounted: a shared (COW / page-cache / SHM) frame is only returned to
        // the pool when its LAST reference goes away.
        if frame_decref(addr) > 0 {
            return;
        }
        word.store(cur | mask, Ordering::Relaxed);
        if addr >= 0x1_0000_0000 {
            use core::sync::atomic::AtomicBool;
            static FREED_ABOVE_4G: AtomicBool = AtomicBool::new(false);
            if !FREED_ABOVE_4G.swap(true, Ordering::Relaxed) {
                crate::serial_println!("[mem] first frame above 4 GiB returned to the pool ({:#x})", addr);
            }
        }
        if let Some(o) = owner_slot(idx) {
            o.store(0, Ordering::Relaxed); // frame is free → no owner
        }
        self.free_count += 1;
        let _ = FRAMES_IN_USE.fetch_update(Ordering::Relaxed, Ordering::Relaxed, |v| Some(v.saturating_sub(1)));
        MEMORY_STATS.record_frame_free();
    }

    /// Number of frames currently available for reuse (diagnostics).
    pub fn reclaimable(&self) -> usize {
        self.free_count
    }
}

unsafe impl FrameAllocator<Size4KiB> for BootInfoFrameAllocator {
    fn allocate_frame(&mut self) -> Option<PhysFrame> {
        // Reuse a reclaimed frame first (closed SHM segments, exited processes).
        if self.free_count > 0 {
            let words = meta_words();
            for _ in 0..words {
                let w = self.scan_word;
                if let Some(wd) = bitmap_word(w) {
                    let word = wd.load(Ordering::Relaxed);
                    if word != 0 {
                        let bit = word.trailing_zeros() as usize;
                        wd.store(word & !(1u64 << bit), Ordering::Relaxed);
                        self.free_count -= 1;
                        let addr = ((w * 64 + bit) as u64) * 4096;
                        frame_set_refcount(addr, 1); // fresh frame starts at one reference
                        FRAMES_IN_USE.fetch_add(1, Ordering::Relaxed);
                        return Some(PhysFrame::containing_address(PhysAddr::new(addr)));
                    }
                }
                self.scan_word = (self.scan_word + 1) % words.max(1);
            }
            // free_count said there was a free frame but none found — desync; fall
            // through to the bump cursor rather than spin.
            self.free_count = 0;
        }
        let (meta_lo, meta_hi) = (META_LO.load(Ordering::Relaxed), META_HI.load(Ordering::Relaxed));
        loop {
            let region = match self.memory_map.iter().nth(self.region_idx) {
                Some(r) => r,
                None => {
                    // Physical RAM is fully exhausted. Surface it once; the user
                    // page-fault path then runs the OOM killer.
                    use core::sync::atomic::AtomicBool;
                    static WARNED: AtomicBool = AtomicBool::new(false);
                    if !WARNED.swap(true, Ordering::Relaxed) {
                        crate::serial_println!(
                            "[mem] physical frame allocator EXHAUSTED (bump cursor at end, free list empty) — OOM handling engaged"
                        );
                    }
                    return None;
                }
            };
            if region.region_type == MemoryRegionType::Usable {
                let start = region.range.start_addr();
                let end = region.range.end_addr();
                let addr = (self.next_addr.max(start) + 0xfff) & !0xfff;
                // Reserve the AP boot-trampoline frame (fixed page below 1 MiB).
                if addr == AP_TRAMPOLINE_FRAME && addr + 4096 <= end {
                    self.next_addr = addr + 4096;
                    continue;
                }
                // Skip the frame-metadata carve-out.
                if addr >= meta_lo && addr < meta_hi {
                    self.next_addr = meta_hi;
                    continue;
                }
                if addr + 4096 <= end {
                    self.next_addr = addr + 4096;
                    if addr >= 0x1_0000_0000 {
                        use core::sync::atomic::AtomicBool;
                        static ABOVE_4G: AtomicBool = AtomicBool::new(false);
                        if !ABOVE_4G.swap(true, Ordering::Relaxed) {
                            crate::serial_println!("[mem] now allocating RAM above 4 GiB (first frame {:#x})", addr);
                        }
                    }
                    frame_set_refcount(addr, 1); // fresh frame starts at one reference
                    FRAMES_IN_USE.fetch_add(1, Ordering::Relaxed);
                    return Some(PhysFrame::containing_address(PhysAddr::new(addr)));
                }
            }
            // Region exhausted (or unusable) — advance to the next one.
            self.region_idx += 1;
            self.next_addr = 0;
        }
    }
}

/// تعيين صفحة إلى إطار
pub fn create_mapping(
    page: Page,
    frame: PhysFrame,
    flags: PageTableFlags,
    mapper: &mut OffsetPageTable,
    frame_allocator: &mut impl FrameAllocator<Size4KiB>,
) -> Result<(), MapError> {
    unsafe {
        mapper.map_to(page, frame, flags, frame_allocator)
            .map_err(|_| MapError::MappingFailed)?
            .flush();
    }
    Ok(())
}

/// أخطاء التعيين
#[derive(Debug)]
pub enum MapError {
    /// فشل التعيين
    MappingFailed,
    /// لا توجد إطارات متاحة
    FrameAllocationFailed,
    RuntimeNotInitialized,
    InvalidRange,
}

fn phys_to_virt(phys_off: u64, phys: PhysAddr) -> VirtAddr {
    VirtAddr::new(phys_off + phys.as_u64())
}

unsafe fn page_table_from_phys_mut(phys_off: u64, phys: PhysAddr) -> &'static mut PageTable {
    &mut *(phys_to_virt(phys_off, phys).as_mut_ptr())
}

unsafe fn page_table_from_phys(phys_off: u64, phys: PhysAddr) -> &'static PageTable {
    &*(phys_to_virt(phys_off, phys).as_ptr())
}

fn supervisor_flags(flags: PageTableFlags) -> PageTableFlags {
    flags & !PageTableFlags::USER_ACCESSIBLE
}

fn user_table_flags() -> PageTableFlags {
    PageTableFlags::PRESENT | PageTableFlags::WRITABLE | PageTableFlags::USER_ACCESSIBLE
}

fn copy_entries_as_supervisor(src: &PageTable, dst: &mut PageTable) {
    for i in 0..512 {
        let src_entry = &src[i];
        if src_entry.is_unused() {
            dst[i].set_unused();
            continue;
        }

        let flags = src_entry.flags();
        if flags.contains(PageTableFlags::PRESENT) {
            dst[i].set_addr(src_entry.addr(), supervisor_flags(flags));
        } else {
            dst[i] = src_entry.clone();
        }
    }
}

fn ensure_user_table_entry(
    entry: &mut PageTableEntry,
    phys_off: u64,
    allocator: &mut BootInfoFrameAllocator,
) -> Result<(), MapError> {
    let flags = entry.flags();
    if flags.contains(PageTableFlags::HUGE_PAGE) {
        return Err(MapError::InvalidRange);
    }
    if flags.contains(PageTableFlags::PRESENT)
        && flags.contains(PageTableFlags::USER_ACCESSIBLE)
    {
        return Ok(());
    }

    let new_frame = allocator
        .allocate_frame()
        .ok_or(MapError::FrameAllocationFailed)?;
    MEMORY_STATS.record_frame_allocation();

    let new_table = unsafe { page_table_from_phys_mut(phys_off, new_frame.start_address()) };
    new_table.zero();

    if flags.contains(PageTableFlags::PRESENT) {
        let old_table = unsafe { page_table_from_phys(phys_off, entry.addr()) };
        copy_entries_as_supervisor(old_table, new_table);
    }

    entry.set_frame(new_frame, user_table_flags());
    Ok(())
}

fn ensure_private_user_page_path(
    pml4: &mut PageTable,
    page: Page<Size4KiB>,
    phys_off: u64,
    allocator: &mut BootInfoFrameAllocator,
) -> Result<(), MapError> {
    ensure_user_table_entry(&mut pml4[page.p4_index()], phys_off, allocator)?;

    let p3 = unsafe { page_table_from_phys_mut(phys_off, pml4[page.p4_index()].addr()) };
    ensure_user_table_entry(&mut p3[page.p3_index()], phys_off, allocator)?;

    let p2 = unsafe { page_table_from_phys_mut(phys_off, p3[page.p3_index()].addr()) };
    ensure_user_table_entry(&mut p2[page.p2_index()], phys_off, allocator)?;

    Ok(())
}

fn user_leaf_entry_mut(
    pml4: &mut PageTable,
    page: Page<Size4KiB>,
    phys_off: u64,
) -> Result<&'static mut PageTableEntry, MapError> {
    let p4 = &pml4[page.p4_index()];
    if !p4.flags().contains(PageTableFlags::PRESENT) {
        return Err(MapError::MappingFailed);
    }

    let p3 = unsafe { page_table_from_phys_mut(phys_off, p4.addr()) };
    let p3e = &p3[page.p3_index()];
    if !p3e.flags().contains(PageTableFlags::PRESENT)
        || p3e.flags().contains(PageTableFlags::HUGE_PAGE)
    {
        return Err(MapError::MappingFailed);
    }

    let p2 = unsafe { page_table_from_phys_mut(phys_off, p3e.addr()) };
    let p2e = &p2[page.p2_index()];
    if !p2e.flags().contains(PageTableFlags::PRESENT)
        || p2e.flags().contains(PageTableFlags::HUGE_PAGE)
    {
        return Err(MapError::MappingFailed);
    }

    let p1 = unsafe { page_table_from_phys_mut(phys_off, p2e.addr()) };
    Ok(&mut p1[page.p1_index()])
}

/// Number of 4 KiB pages from `page` to the end of the first missing (or huge)
/// upper-level table entry on its path — pages a range walk can skip because
/// they have no leaf. 1 if the path is complete. Keeps user-sized walks
/// (munmap/mprotect over terabytes of empty VA) from spinning for minutes with
/// the frame-allocator lock held.
fn pages_without_leaf(pml4: &PageTable, page: Page<Size4KiB>, phys_off: u64) -> u64 {
    let va = page.start_address().as_u64();
    let skip = |shift: u32| (((va >> shift) + 1) << shift).wrapping_sub(va) >> 12;
    let p4 = &pml4[page.p4_index()];
    if !p4.flags().contains(PageTableFlags::PRESENT) || p4.flags().contains(PageTableFlags::HUGE_PAGE) {
        return skip(39);
    }
    let p3 = unsafe { page_table_from_phys(phys_off, p4.addr()) };
    let p3e = &p3[page.p3_index()];
    if !p3e.flags().contains(PageTableFlags::PRESENT) || p3e.flags().contains(PageTableFlags::HUGE_PAGE) {
        return skip(30);
    }
    let p2 = unsafe { page_table_from_phys(phys_off, p3e.addr()) };
    let p2e = &p2[page.p2_index()];
    if !p2e.flags().contains(PageTableFlags::PRESENT) || p2e.flags().contains(PageTableFlags::HUGE_PAGE) {
        return skip(21);
    }
    1
}

fn user_leaf_entry(
    pml4: &PageTable,
    page: Page<Size4KiB>,
    phys_off: u64,
) -> Result<&'static PageTableEntry, MapError> {
    let p4 = &pml4[page.p4_index()];
    let p4_flags = p4.flags();
    if !p4_flags.contains(PageTableFlags::PRESENT)
        || !p4_flags.contains(PageTableFlags::USER_ACCESSIBLE)
        || p4_flags.contains(PageTableFlags::HUGE_PAGE)
    {
        return Err(MapError::MappingFailed);
    }

    let p3 = unsafe { page_table_from_phys(phys_off, p4.addr()) };
    let p3e = &p3[page.p3_index()];
    let p3_flags = p3e.flags();
    if !p3_flags.contains(PageTableFlags::PRESENT)
        || !p3_flags.contains(PageTableFlags::USER_ACCESSIBLE)
        || p3_flags.contains(PageTableFlags::HUGE_PAGE)
    {
        return Err(MapError::MappingFailed);
    }

    let p2 = unsafe { page_table_from_phys(phys_off, p3e.addr()) };
    let p2e = &p2[page.p2_index()];
    let p2_flags = p2e.flags();
    if !p2_flags.contains(PageTableFlags::PRESENT)
        || !p2_flags.contains(PageTableFlags::USER_ACCESSIBLE)
        || p2_flags.contains(PageTableFlags::HUGE_PAGE)
    {
        return Err(MapError::MappingFailed);
    }

    let p1 = unsafe { page_table_from_phys(phys_off, p2e.addr()) };
    Ok(&p1[page.p1_index()])
}

/// Validate that a user virtual range is backed by present user pages in a
/// process page table.  This is used before syscall copy-in/copy-out so a bad
/// Ring 3 pointer returns `EFAULT` instead of faulting in kernel mode.
pub fn validate_user_range_in_pml4(
    pml4_phys: PhysAddr,
    ptr: u64,
    len: usize,
    write: bool,
    execute: bool,
) -> Result<(), MapError> {
    if len == 0 {
        return Ok(());
    }
    if ptr == 0 || ptr >= USER_VADDR_TOP {
        return Err(MapError::InvalidRange);
    }

    let end = ptr
        .checked_add(len as u64)
        .and_then(|end_exclusive| end_exclusive.checked_sub(1))
        .ok_or(MapError::InvalidRange)?;
    if end >= USER_VADDR_TOP {
        return Err(MapError::InvalidRange);
    }

    let phys_off = PHYSICAL_MEMORY_OFFSET.load(Ordering::SeqCst);
    if phys_off == 0 {
        return Err(MapError::RuntimeNotInitialized);
    }

    let pml4 = unsafe { page_table_from_phys(phys_off, pml4_phys) };
    let page_start = Page::containing_address(VirtAddr::new(ptr));
    let page_end = Page::containing_address(VirtAddr::new(end));

    for page in Page::range_inclusive(page_start, page_end) {
        // A missing table path is "not present" (e.g. an untouched file mapping).
        let mut flags = match user_leaf_entry(pml4, page, phys_off) {
            Ok(leaf) => leaf.flags(),
            Err(_) => PageTableFlags::empty(),
        };

        // Lazily-mapped demand-zero page (not present + BIT_9 marker): the page is
        // legitimately reserved (BSS/heap), just not faulted in yet. A user thread
        // would fault it in on first touch, but here the *kernel* is about to read
        // or write it directly (e.g. filling a syscall's untouched .bss out-buffer),
        // and that access uses these page tables — so materialize the frame now,
        // before the copy, instead of rejecting it as unmapped. Without this, any
        // syscall that writes into a never-touched BSS buffer (e.g. `ps` →
        // SYS_PROCINFO) fails with EFAULT once demand-zero BSS is in effect.
        //
        // The same holds for the other lazily-backed kinds (zram-swapped pages,
        // memory-mapped file pages, a write into a copy-on-write page): resolve
        // them now with bounded locking (`kernel_prefault`).
        let needs_fault = !flags.contains(PageTableFlags::PRESENT)
            || (write && !flags.contains(PageTableFlags::WRITABLE) && flags.contains(PTE_COW));
        if needs_fault && kernel_prefault(pml4_phys, page.start_address().as_u64(), write) {
            flags = user_leaf_entry(pml4, page, phys_off)?.flags();
        }

        if !flags.contains(PageTableFlags::PRESENT)
            || !flags.contains(PageTableFlags::USER_ACCESSIBLE)
        {
            return Err(MapError::MappingFailed);
        }
        if write && !flags.contains(PageTableFlags::WRITABLE) {
            return Err(MapError::MappingFailed);
        }
        if execute && flags.contains(PageTableFlags::NO_EXECUTE) {
            return Err(MapError::MappingFailed);
        }
    }

    Ok(())
}

/// DIAGNOSTIC: read one aligned `u64` from a user virtual address in `pml4_phys`,
/// SMAP-safe, returning `None` unless the page is actually PRESENT (never triggers
/// a demand-zero/page fault). Lets the page-fault handler walk a faulting process's
/// stack for a backtrace without risking a nested fault. `pml4_phys` must be the
/// address space currently active in CR3 (the read dereferences the live mapping).
pub fn read_user_u64_diag(pml4_phys: PhysAddr, addr: u64) -> Option<u64> {
    if addr == 0 || addr % 8 != 0 || addr >= USER_VADDR_TOP {
        return None;
    }
    let phys_off = PHYSICAL_MEMORY_OFFSET.load(Ordering::SeqCst);
    if phys_off == 0 {
        return None;
    }
    let pml4 = unsafe { page_table_from_phys(phys_off, pml4_phys) };
    let page = Page::<Size4KiB>::containing_address(VirtAddr::new(addr));
    let leaf = user_leaf_entry(pml4, page, phys_off).ok()?;
    if !leaf.flags().contains(PageTableFlags::PRESENT) {
        return None;
    }
    let mut v = 0u64;
    crate::kernel::fpu::user_access_begin();
    let left = unsafe { user_copy_raw(&mut v as *mut u64 as *mut u8, addr as *const u8, 8) };
    crate::kernel::fpu::user_access_end();
    (left == 0).then_some(v)
}

// Fault-tolerant byte copy for kernel accesses to user memory. Validation runs
// before every copy, but another thread of the same process (on another CPU) can
// munmap/mprotect the range between the check and the copy; a plain memcpy would
// then take an unresolvable kernel-mode page fault and panic the whole system.
// The page-fault handler redirects a fault on `mikro_user_copy_insn` to
// `mikro_user_copy_fixup` (see `user_copy_fixup`), so the copy just stops short.
// `rep movsb` is restartable: on a fault RCX holds the bytes not yet copied.
#[cfg(target_arch = "x86_64")]
core::arch::global_asm!(
    ".global mikro_user_copy",
    "mikro_user_copy:",
    "cld",
    "mov rcx, rdx",
    ".global mikro_user_copy_insn",
    "mikro_user_copy_insn:",
    "rep movsb",
    ".global mikro_user_copy_fixup",
    "mikro_user_copy_fixup:",
    "mov rax, rcx",
    "ret",
);

// aarch64: the same contract as a byte loop (x0 dst, x1 src, x2 len → x0 =
// bytes left). Both the load and the store can fault — the store when the
// copy goes TO user memory — so each is a fixup site.
#[cfg(target_arch = "aarch64")]
core::arch::global_asm!(
    ".global mikro_user_copy",
    "mikro_user_copy:",
    "    cbz x2, 2f",
    "1:",
    ".global mikro_user_copy_insn",
    "mikro_user_copy_insn:",
    "    ldrb w3, [x1]",
    ".global mikro_user_copy_insn2",
    "mikro_user_copy_insn2:",
    "    strb w3, [x0]",
    "    add x0, x0, #1",
    "    add x1, x1, #1",
    "    subs x2, x2, #1",
    "    b.ne 1b",
    "2:",
    ".global mikro_user_copy_fixup",
    "mikro_user_copy_fixup:",
    "    mov x0, x2",
    "    ret",
);

extern "C" {
    fn mikro_user_copy(dst: *mut u8, src: *const u8, len: usize) -> usize;
    static mikro_user_copy_insn: u8;
    #[cfg(target_arch = "aarch64")]
    static mikro_user_copy_insn2: u8;
    static mikro_user_copy_fixup: u8;
}

/// Copy `len` bytes between kernel and (already validated) user memory. Returns
/// the number of bytes NOT copied (0 on success). The caller must have user
/// access enabled (SMAP `stac`) and the target address space active in CR3.
///
/// # Safety
/// `dst`/`src` must be valid for `len` bytes, except that a user-half page may
/// disappear concurrently (that case is caught and reported, not a fault).
pub unsafe fn user_copy_raw(dst: *mut u8, src: *const u8, len: usize) -> usize {
    mikro_user_copy(dst, src, len)
}

/// Page-fault fixup for [`user_copy_raw`]: if a kernel-mode fault at `rip` is the
/// user-copy instruction, return the RIP to resume at instead of panicking.
pub fn user_copy_fixup(rip: u64) -> Option<u64> {
    let insn = core::ptr::addr_of!(mikro_user_copy_insn) as u64;
    let fixup = core::ptr::addr_of!(mikro_user_copy_fixup) as u64;
    #[cfg(target_arch = "aarch64")]
    let insn2 = unsafe { core::ptr::addr_of!(mikro_user_copy_insn2) as u64 };
    #[cfg(target_arch = "x86_64")]
    let insn2 = insn;
    (rip == insn || rip == insn2).then_some(fixup)
}

fn copy_into_mapped_frames(
    phys_off: u64,
    vaddr: u64,
    data: &[u8],
    mappings: &[(u64, PhysFrame)],
) {
    let segment_start = vaddr;
    let file_end = vaddr.saturating_add(data.len() as u64);

    for (page_base, frame) in mappings {
        let frame_virt = phys_to_virt(phys_off, frame.start_address()).as_mut_ptr::<u8>();

        // Clear the full page, not just the segment slice, so no stale
        // physical-memory bytes can leak into user mode.
        unsafe {
            core::ptr::write_bytes(frame_virt, 0, 4096);
        }

        if data.is_empty() || *page_base >= file_end {
            continue;
        }

        let page_end = page_base.saturating_add(4096);
        let copy_start = core::cmp::max(*page_base, segment_start);
        let copy_end = core::cmp::min(page_end, file_end);
        if copy_start >= copy_end {
            continue;
        }

        let dst_offset = (copy_start - *page_base) as usize;
        let src_offset = (copy_start - segment_start) as usize;
        let copy_len = (copy_end - copy_start) as usize;

        unsafe {
            core::ptr::copy_nonoverlapping(
                data.as_ptr().add(src_offset),
                frame_virt.add(dst_offset),
                copy_len,
            );
        }
    }
}

/// Install runtime mapping state so later subsystems (ELF loader, user mode)
/// can create mappings after early boot.
pub fn install_runtime_manager(
    physical_memory_offset: VirtAddr,
    frame_allocator: BootInfoFrameAllocator,
) {
    use x86_64::registers::control::Cr3;

    let (kernel_pml4, _) = Cr3::read();
    KERNEL_PML4_PHYS.store(kernel_pml4.start_address().as_u64(), Ordering::SeqCst);
    PHYSICAL_MEMORY_OFFSET.store(physical_memory_offset.as_u64(), Ordering::SeqCst);
    *RUNTIME_FRAME_ALLOCATOR.lock() = Some(frame_allocator);
}

/// Return the physical memory offset (virtual base of the identity mapping).
pub fn get_phys_offset() -> u64 {
    PHYSICAL_MEMORY_OFFSET.load(Ordering::SeqCst)
}

/// Return the boot/kernel PML4 captured during memory-manager installation.
pub fn kernel_page_table_phys() -> Option<PhysAddr> {
    let phys = KERNEL_PML4_PHYS.load(Ordering::SeqCst);
    if phys == 0 {
        None
    } else {
        Some(PhysAddr::new(phys))
    }
}

/// Restore the boot/kernel address space.
pub fn switch_to_kernel_address_space() {
    if let Some(phys) = kernel_page_table_phys() {
        unsafe {
            switch_address_space(phys);
        }
    }
}

/// Run a mapping operation with access to the active offset page table and
/// global frame allocator.
pub fn with_runtime_mapper<T>(
    f: impl FnOnce(&mut OffsetPageTable<'static>, &mut BootInfoFrameAllocator) -> Result<T, MapError>,
) -> Result<T, MapError> {
    let phys_off = PHYSICAL_MEMORY_OFFSET.load(Ordering::SeqCst);
    if phys_off == 0 {
        return Err(MapError::RuntimeNotInitialized);
    }

    let mut alloc_guard = RUNTIME_FRAME_ALLOCATOR.lock();
    let frame_allocator = alloc_guard
        .as_mut()
        .ok_or(MapError::RuntimeNotInitialized)?;

    let mut mapper = unsafe { init(VirtAddr::new(phys_off)) };
    f(&mut mapper, frame_allocator)
}

/// Return `count` consecutive 4 KiB frames starting at physical `start` to the
/// allocator. Used to roll back a partial contiguous run on failure.
fn free_contiguous(alloc: &mut BootInfoFrameAllocator, start: u64, count: usize) {
    for j in 0..count {
        let addr = start + (j as u64) * 4096;
        alloc.deallocate_frame(PhysFrame::containing_address(PhysAddr::new(addr)));
    }
}

/// Allocate `pages` physically-contiguous 4 KiB frames for device DMA.
///
/// Returns `(phys_addr, virt_addr)` where `phys_addr` is what a bus-mastering
/// device programs into its descriptors, and `virt_addr` (= phys + physical
/// memory offset, i.e. the identity map) is how the kernel reads/writes the
/// buffer. The region is zeroed. The frame allocator hands out frames in
/// ascending order, so a short run is contiguous; we verify and fail otherwise.
pub fn alloc_dma(pages: usize) -> Option<(u64, u64)> {
    if pages == 0 {
        return None;
    }
    let phys = with_runtime_mapper(|_mapper, alloc| {
        let first = alloc.allocate_frame().ok_or(MapError::FrameAllocationFailed)?;
        let start = first.start_address().as_u64();
        for i in 1..pages {
            let f = match alloc.allocate_frame() {
                Some(f) => f,
                // OOM mid-run — give back every frame allocated so far rather than
                // leaking the partial run.
                None => {
                    free_contiguous(alloc, start, i);
                    return Err(MapError::FrameAllocationFailed);
                }
            };
            if f.start_address().as_u64() != start + (i as u64) * 4096 {
                // Non-contiguous run — cannot use for a single DMA region. Return the
                // contiguous prefix AND this stray frame so none are leaked.
                free_contiguous(alloc, start, i);
                alloc.deallocate_frame(f);
                return Err(MapError::FrameAllocationFailed);
            }
        }
        Ok(start)
    })
    .ok()?;

    let phys_off = get_phys_offset();
    let virt = phys + phys_off;
    unsafe {
        core::ptr::write_bytes(virt as *mut u8, 0, pages * 4096);
    }
    Some((phys, virt))
}

/// `alloc_dma` for devices that can only address 32-bit physical memory (AC97
/// BDL entries/BDBAR, RTL8139 RBSTART/TSAD). A region reaching past 4 GiB is
/// returned to the allocator and refused: programming its address truncated to
/// 32 bits would point the bus master at unrelated (kernel / other-process) RAM.
pub fn alloc_dma32(pages: usize) -> Option<(u64, u64)> {
    let (phys, virt) = alloc_dma(pages)?;
    if phys + (pages as u64) * 4096 > 0x1_0000_0000 {
        let frames: alloc::vec::Vec<PhysFrame> = (0..pages as u64)
            .map(|i| PhysFrame::containing_address(PhysAddr::new(phys + i * 4096)))
            .collect();
        free_frames(&frames);
        return None;
    }
    Some((phys, virt))
}

/// Map a userspace segment, copy file bytes into it, and zero the bss tail.
pub fn map_user_segment(vaddr: u64, data: &[u8], memsz: usize, final_flags: PageTableFlags) -> Result<(), MapError> {
    if memsz == 0 {
        return Ok(());
    }
    if data.len() > memsz {
        return Err(MapError::InvalidRange);
    }
    // The whole range MUST lie in the user half: this function maps then writes
    // (zero-fill + copy) directly to `vaddr`, so a kernel or non-canonical address
    // would let a caller corrupt kernel memory (and `VirtAddr::new` would panic on
    // a non-canonical value). Validate before touching anything.
    let end_va = vaddr
        .checked_add(memsz as u64 - 1)
        .ok_or(MapError::InvalidRange)?;
    if vaddr == 0 || end_va >= USER_VADDR_TOP {
        return Err(MapError::InvalidRange);
    }

    let start = VirtAddr::new(vaddr);
    let end_u64 = start
        .as_u64()
        .checked_add(memsz.saturating_sub(1) as u64)
        .ok_or(MapError::InvalidRange)?;
    let end = VirtAddr::new(end_u64);

    with_runtime_mapper(|mapper, frame_allocator| {
        let page_start = Page::containing_address(start);
        let page_end = Page::containing_address(end);
        let load_flags = final_flags | PageTableFlags::WRITABLE;

        for page in Page::range_inclusive(page_start, page_end) {
            let frame = frame_allocator
                .allocate_frame()
                .ok_or(MapError::FrameAllocationFailed)?;
            unsafe {
                mapper
                    .map_to(page, frame, load_flags, frame_allocator)
                    .map_err(|_| MapError::MappingFailed)?
                    .flush();
            }
            MEMORY_STATS.record_frame_allocation();
        }

        // SAFETY: pages above were mapped in current address space.
        unsafe {
            core::ptr::write_bytes(vaddr as *mut u8, 0, memsz);
            if !data.is_empty() {
                core::ptr::copy_nonoverlapping(data.as_ptr(), vaddr as *mut u8, data.len());
            }
        }

        if !final_flags.contains(PageTableFlags::WRITABLE) {
            for page in Page::range_inclusive(page_start, page_end) {
                unsafe {
                    mapper
                        .update_flags(page, final_flags)
                        .map_err(|_| MapError::MappingFailed)?
                        .flush();
                }
            }
        }

        Ok(())
    })
}

/// Map a userspace segment into a specific process page table.
///
/// The target PML4 does not need to be active.  Page contents are populated via
/// the bootloader's physical-memory window, which keeps kernel CR3 free of
/// transient user mappings and lets each process own private physical frames.
pub fn map_user_segment_in_pml4(
    pml4_phys: PhysAddr,
    vaddr: u64,
    data: &[u8],
    memsz: usize,
    final_flags: PageTableFlags,
) -> Result<(), MapError> {
    if memsz == 0 {
        return Ok(());
    }
    if data.len() > memsz {
        return Err(MapError::InvalidRange);
    }
    if vaddr == 0 || vaddr >= 0x0000_8000_0000_0000 {
        return Err(MapError::InvalidRange);
    }

    let end_u64 = vaddr
        .checked_add(memsz.saturating_sub(1) as u64)
        .ok_or(MapError::InvalidRange)?;
    if end_u64 >= 0x0000_8000_0000_0000 {
        return Err(MapError::InvalidRange);
    }

    let phys_off = PHYSICAL_MEMORY_OFFSET.load(Ordering::SeqCst);
    if phys_off == 0 {
        return Err(MapError::RuntimeNotInitialized);
    }

    let mut alloc_guard = RUNTIME_FRAME_ALLOCATOR.lock();
    let frame_allocator = alloc_guard
        .as_mut()
        .ok_or(MapError::RuntimeNotInitialized)?;

    let pml4 = unsafe { page_table_from_phys_mut(phys_off, pml4_phys) };

    let start = VirtAddr::new(vaddr);
    let end = VirtAddr::new(end_u64);
    let page_start = Page::containing_address(start);
    let page_end = Page::containing_address(end);
    let load_flags = final_flags
        | PageTableFlags::PRESENT
        | PageTableFlags::USER_ACCESSIBLE
        | PageTableFlags::WRITABLE;
    let mut mappings: Vec<(u64, PhysFrame)> = Vec::new();

    for page in Page::range_inclusive(page_start, page_end) {
        ensure_private_user_page_path(pml4, page, phys_off, frame_allocator)?;

        let frame = frame_allocator
            .allocate_frame()
            .ok_or(MapError::FrameAllocationFailed)?;
        let leaf = user_leaf_entry_mut(pml4, page, phys_off)?;
        if !leaf.is_unused() {
            return Err(MapError::MappingFailed);
        }
        leaf.set_frame(frame, load_flags);

        MEMORY_STATS.record_frame_allocation();
        mappings.push((page.start_address().as_u64(), frame));
    }

    copy_into_mapped_frames(phys_off, vaddr, data, &mappings);

    if !final_flags.contains(PageTableFlags::WRITABLE) {
        let final_flags = final_flags | PageTableFlags::PRESENT | PageTableFlags::USER_ACCESSIBLE;
        for page in Page::range_inclusive(page_start, page_end) {
            let leaf = user_leaf_entry_mut(pml4, page, phys_off)?;
            leaf.set_flags(final_flags);
        }
    }

    Ok(())
}

/// Map an existing physical region (e.g. the linear framebuffer) into a process
/// page table at `vaddr`, user-accessible and writable, uncached (MMIO). Unlike
/// [`map_user_segment_in_pml4`] this does NOT allocate backing frames — it points
/// the user pages straight at `phys`, so a userspace compositor can present by
/// writing/`memcpy`-ing directly into the framebuffer instead of a copying
/// syscall. Re-mapping the same range is idempotent (the leaf is overwritten).
pub fn map_physical_in_pml4(
    pml4_phys: PhysAddr,
    vaddr: u64,
    phys: u64,
    bytes: u64,
) -> Result<(), MapError> {
    if bytes == 0 {
        return Ok(());
    }
    if vaddr == 0 || vaddr >= 0x0000_8000_0000_0000 {
        return Err(MapError::InvalidRange);
    }
    let end_u64 = vaddr
        .checked_add(bytes.saturating_sub(1))
        .ok_or(MapError::InvalidRange)?;
    if end_u64 >= 0x0000_8000_0000_0000 {
        return Err(MapError::InvalidRange);
    }

    let phys_off = PHYSICAL_MEMORY_OFFSET.load(Ordering::SeqCst);
    if phys_off == 0 {
        return Err(MapError::RuntimeNotInitialized);
    }

    let mut alloc_guard = RUNTIME_FRAME_ALLOCATOR.lock();
    let frame_allocator = alloc_guard
        .as_mut()
        .ok_or(MapError::RuntimeNotInitialized)?;

    let pml4 = unsafe { page_table_from_phys_mut(phys_off, pml4_phys) };

    // W^X: MMIO (the framebuffer) is data the compositor writes pixels into — never
    // code. Map it NO_EXECUTE so a write primitive into the mapped region can't be
    // turned into instruction fetch.
    let flags = PageTableFlags::PRESENT
        | PageTableFlags::WRITABLE
        | PageTableFlags::USER_ACCESSIBLE
        | PageTableFlags::NO_CACHE
        | PageTableFlags::NO_EXECUTE;

    let page_start = Page::<x86_64::structures::paging::Size4KiB>::containing_address(VirtAddr::new(vaddr));
    let page_end = Page::containing_address(VirtAddr::new(end_u64));

    let mut offset: u64 = 0;
    for page in Page::range_inclusive(page_start, page_end) {
        ensure_private_user_page_path(pml4, page, phys_off, frame_allocator)?;
        let frame = PhysFrame::containing_address(PhysAddr::new(phys + offset));
        let leaf = user_leaf_entry_mut(pml4, page, phys_off)?;
        leaf.set_frame(frame, flags);
        offset += 0x1000;
    }

    Ok(())
}

/// Map a physical RAM range **read-only** + user-accessible + NX (cacheable) into a
/// process's PML4 — used for the R8 vDSO page (the kernel writes it; userspace only
/// reads). Like [`map_physical_in_pml4`] but without `WRITABLE`/`NO_CACHE`.
pub fn map_readonly_in_pml4(
    pml4_phys: PhysAddr,
    vaddr: u64,
    phys: u64,
    bytes: u64,
) -> Result<(), MapError> {
    if bytes == 0 {
        return Ok(());
    }
    if vaddr == 0 || vaddr >= 0x0000_8000_0000_0000 {
        return Err(MapError::InvalidRange);
    }
    let end_u64 = vaddr.checked_add(bytes.saturating_sub(1)).ok_or(MapError::InvalidRange)?;
    if end_u64 >= 0x0000_8000_0000_0000 {
        return Err(MapError::InvalidRange);
    }
    let phys_off = PHYSICAL_MEMORY_OFFSET.load(Ordering::SeqCst);
    if phys_off == 0 {
        return Err(MapError::RuntimeNotInitialized);
    }
    let mut alloc_guard = RUNTIME_FRAME_ALLOCATOR.lock();
    let frame_allocator = alloc_guard.as_mut().ok_or(MapError::RuntimeNotInitialized)?;
    let pml4 = unsafe { page_table_from_phys_mut(phys_off, pml4_phys) };
    // PRESENT | USER | NX, **no WRITABLE** — read-only to Ring 3.
    let flags = PageTableFlags::PRESENT
        | PageTableFlags::USER_ACCESSIBLE
        | PageTableFlags::NO_EXECUTE;
    let page_start = Page::<x86_64::structures::paging::Size4KiB>::containing_address(VirtAddr::new(vaddr));
    let page_end = Page::containing_address(VirtAddr::new(end_u64));
    let mut offset: u64 = 0;
    for page in Page::range_inclusive(page_start, page_end) {
        ensure_private_user_page_path(pml4, page, phys_off, frame_allocator)?;
        let frame = PhysFrame::containing_address(PhysAddr::new(phys + offset));
        let leaf = user_leaf_entry_mut(pml4, page, phys_off)?;
        leaf.set_frame(frame, flags);
        offset += 0x1000;
    }
    Ok(())
}

/// Allocate `n` zeroed 4 KiB frames for shared memory. Unlike [`alloc_dma`] the
/// frames need NOT be contiguous (SHM maps them page-by-page), so this never
/// fails on fragmentation. Each frame is zeroed through the physical-memory
/// offset window. The frames are returned to the caller, who is responsible for
/// recording them (the boot allocator is monotonic and never reclaims them).
pub fn alloc_zeroed_frames(n: usize) -> Option<Vec<PhysFrame>> {
    if n == 0 {
        return None;
    }
    let phys_off = get_phys_offset();
    if phys_off == 0 {
        return None;
    }
    let mut frames: Vec<PhysFrame> = Vec::with_capacity(n);
    let ok = with_runtime_mapper(|_mapper, alloc| {
        for _ in 0..n {
            let f = match alloc.allocate_frame() {
                Some(f) => f,
                // OOM mid-run — return the frames already taken so this partial
                // allocation isn't leaked, then report failure.
                None => {
                    // `deallocate_frame` already calls `MEMORY_STATS.record_frame_free()`
                    // when it actually returns a frame — do NOT decrement again here or
                    // the free counter is double-counted for each rolled-back frame.
                    for &pf in &frames {
                        alloc.deallocate_frame(pf);
                    }
                    frames.clear();
                    return Err(MapError::FrameAllocationFailed);
                }
            };
            unsafe {
                core::ptr::write_bytes((f.start_address().as_u64() + phys_off) as *mut u8, 0, 4096);
            }
            MEMORY_STATS.record_frame_allocation();
            frames.push(f);
        }
        Ok(())
    })
    .is_ok();
    if ok {
        Some(frames)
    } else {
        None
    }
}

/// Return `frames` to the allocator's reclaim stack so later allocations reuse
/// them. Caller must guarantee the frames are no longer mapped in any live
/// address space (e.g. an SHM segment after its last attachment is dropped).
/// Number of frames currently parked in the reclaim free-list (diagnostics):
/// rises as processes exit and their frames are returned.
pub fn reclaimable_frames() -> usize {
    RUNTIME_FRAME_ALLOCATOR
        .lock()
        .as_ref()
        .map(|a| a.reclaimable())
        .unwrap_or(0)
}

pub fn free_frames(frames: &[PhysFrame]) {
    let mut guard = RUNTIME_FRAME_ALLOCATOR.lock();
    if let Some(alloc) = guard.as_mut() {
        for f in frames {
            alloc.deallocate_frame(*f);
        }
    }
}

/// Map an explicit list of (possibly non-contiguous) physical frames into a
/// process page table at `vaddr`, user-accessible, writable, and CACHED (RAM,
/// write-back — unlike [`map_physical_in_pml4`] which is `NO_CACHE` for MMIO).
/// This is the shared-memory mapping primitive: the same frames can be mapped
/// into several processes (each at its own `vaddr`) so they share one buffer.
pub fn map_frames_in_pml4(pml4_phys: PhysAddr, vaddr: u64, frames: &[PhysFrame]) -> Result<(), MapError> {
    if frames.is_empty() {
        return Ok(());
    }
    if vaddr == 0 || vaddr >= 0x0000_8000_0000_0000 {
        return Err(MapError::InvalidRange);
    }
    let bytes = (frames.len() as u64) * 0x1000;
    let end_u64 = vaddr.checked_add(bytes - 1).ok_or(MapError::InvalidRange)?;
    if end_u64 >= 0x0000_8000_0000_0000 {
        return Err(MapError::InvalidRange);
    }

    let phys_off = PHYSICAL_MEMORY_OFFSET.load(Ordering::SeqCst);
    if phys_off == 0 {
        return Err(MapError::RuntimeNotInitialized);
    }

    let mut alloc_guard = RUNTIME_FRAME_ALLOCATOR.lock();
    let frame_allocator = alloc_guard.as_mut().ok_or(MapError::RuntimeNotInitialized)?;
    let pml4 = unsafe { page_table_from_phys_mut(phys_off, pml4_phys) };

    // W^X: shared memory holds window surfaces / IPC payloads — data, never code.
    // Map NO_EXECUTE so a shared buffer can't be used as a W+X code-injection target
    // (it is writable by, and visible to, multiple processes).
    let flags = PageTableFlags::PRESENT
        | PageTableFlags::WRITABLE
        | PageTableFlags::USER_ACCESSIBLE
        | PageTableFlags::NO_EXECUTE;
    // Flush any prior translation for these VAs from the local TLB when mapping
    // into the active address space, so overwriting a leaf (e.g. an SHM re-attach
    // into a recycled VA slot) can't leave a stale entry pointing at old frames.
    let active = x86_64::registers::control::Cr3::read().0.start_address();
    let mut page = Page::<Size4KiB>::containing_address(VirtAddr::new(vaddr));
    for &frame in frames {
        ensure_private_user_page_path(pml4, page, phys_off, frame_allocator)?;
        let leaf = user_leaf_entry_mut(pml4, page, phys_off)?;
        leaf.set_frame(frame, flags);
        if pml4_phys == active {
            x86_64::instructions::tlb::flush(page.start_address());
        }
        page += 1;
    }
    Ok(())
}

/// Tear down a previously-mapped user VA range (mark `pages` leaf entries
/// unused). Does NOT free the backing frames — the boot allocator can't reclaim
/// them and another process may still map the same SHM frames.
pub fn unmap_user_range(pml4_phys: PhysAddr, vaddr: u64, pages: usize) -> Result<(), MapError> {
    if pages == 0 {
        return Ok(());
    }
    // The whole range MUST lie in the user half. Without this a bad (vaddr, pages)
    // — a non-canonical address, or one that wraps — could walk into and clear
    // kernel/shared supervisor page-table entries. Also guards the loop arithmetic.
    let span = (pages as u64).checked_mul(0x1000).ok_or(MapError::InvalidRange)?;
    let end = vaddr.checked_add(span).ok_or(MapError::InvalidRange)?;
    if vaddr == 0 || vaddr % 0x1000 != 0 || end > USER_VADDR_TOP {
        return Err(MapError::InvalidRange);
    }
    let phys_off = PHYSICAL_MEMORY_OFFSET.load(Ordering::SeqCst);
    if phys_off == 0 {
        return Err(MapError::RuntimeNotInitialized);
    }
    // ADDRESS-SPACE LOCK: hold RUNTIME_FRAME_ALLOCATOR for the whole walk even though
    // we don't allocate. It is the de-facto address-space lock — every page-table
    // MUTATOR (map_*, try_demand_zero, free_user_address_space) holds it. Before this
    // fix `unmap_user_range` was the lone mutator that built `&mut PageTable` and
    // edited leaves WITHOUT it, so a concurrent map of the same address space could
    // alias `&'static mut PageTable` (UB) and race the structural walk. Serializing
    // here makes all page-table mutation mutually exclusive.
    let mut _as_guard = RUNTIME_FRAME_ALLOCATOR.lock();
    let pml4 = unsafe { page_table_from_phys_mut(phys_off, pml4_phys) };
    // When tearing down the ACTIVE address space, flush each cleared entry from
    // the local TLB so a stale (writable) translation can't outlive the unmap —
    // e.g. an SHM detach whose frames are handed straight back to the allocator
    // and may be reused by another process while this one keeps executing.
    let active = x86_64::registers::control::Cr3::read().0.start_address();
    let mut page = Page::<Size4KiB>::containing_address(VirtAddr::new(vaddr));
    for i in 0..pages {
        if let Ok(leaf) = user_leaf_entry_mut(pml4, page, phys_off) {
            if let Some(orig) = release_swap_marker(leaf, pml4_phys) {
                if let Some(a) = _as_guard.as_mut() {
                    a.deallocate_frame(PhysFrame::containing_address(PhysAddr::new(orig)));
                }
            }
            leaf.set_unused();
            if pml4_phys == active {
                x86_64::instructions::tlb::flush(page.start_address());
            }
        }
        if i + 1 < pages {
            page += 1; // never step to the non-canonical page past the user half
        }
    }
    drop(_as_guard);
    Ok(())
}

/// If `leaf` is a zram swap marker, drop its slot reference (and, for a slot
/// whose swap-out had not committed, return its original frame — the caller,
/// holding the frame-allocator lock, must free it).
fn release_swap_marker(leaf: &PageTableEntry, pml4_phys: PhysAddr) -> Option<u64> {
    let f = leaf.flags();
    if f.contains(PageTableFlags::PRESENT) || !f.contains(PTE_SWAPPED) {
        return None;
    }
    let slot = (leaf.addr().as_u64() >> 12) as u32;
    acct::swapped_delta(pml4_phys.as_u64(), -1);
    zram::free_slot(slot)
}

/// Apply a protection change to a user VA range: adjust the WRITABLE bit on every
/// PRESENT leaf (keeping NO_EXECUTE — this path never grants execute, W^X holds).
/// Returns the number of leaves actually modified.
///
/// This makes `mprotect(…, PROT_READ)` a REAL read-only downgrade for pages that
/// are resident, instead of the previous silent no-op that returned success while
/// leaving the pages writable (a false security guarantee). LIMITATION: not-present
/// demand-zero pages carry no PTE to modify here, so a range that has never been
/// touched is materialized RW on first fault; callers wanting a hard guarantee must
/// touch the range first. Only the shared framebuffer/SHM/vDSO window is refused (its
/// mappings are not the caller's to reprotect).
pub fn protect_user_range(pml4_phys: PhysAddr, vaddr: u64, pages: usize, writable: bool) -> Result<usize, MapError> {
    if pages == 0 {
        return Ok(0);
    }
    const SHARED_LO: u64 = 0x0000_6000_0000_0000;
    const SHARED_HI: u64 = 0x0000_7000_0000_0000;
    let span = (pages as u64).checked_mul(0x1000).ok_or(MapError::InvalidRange)?;
    let end = vaddr.checked_add(span).ok_or(MapError::InvalidRange)?;
    if vaddr == 0 || vaddr % 0x1000 != 0 || end > USER_VADDR_TOP {
        return Err(MapError::InvalidRange);
    }
    let phys_off = PHYSICAL_MEMORY_OFFSET.load(Ordering::SeqCst);
    if phys_off == 0 {
        return Err(MapError::RuntimeNotInitialized);
    }
    let _as_guard = RUNTIME_FRAME_ALLOCATOR.lock();
    let pml4 = unsafe { page_table_from_phys_mut(phys_off, pml4_phys) };
    let active = x86_64::registers::control::Cr3::read().0.start_address();
    let mut page = Page::<Size4KiB>::containing_address(VirtAddr::new(vaddr));
    let mut changed = 0usize;
    if vaddr < SHARED_HI && end > SHARED_LO {
        return Err(MapError::InvalidRange); // not the caller's mapping to reprotect
    }
    let mut done: u64 = 0;
    while done < pages as u64 {
        let gap = pages_without_leaf(pml4, page, phys_off);
        if gap > 1 {
            done = done.saturating_add(gap);
            if done < pages as u64 {
                page = Page::containing_address(VirtAddr::new(vaddr + done * 0x1000));
            }
            continue;
        }
        done += 1;
        if let Ok(leaf) = user_leaf_entry_mut(pml4, page, phys_off) {
            let flags = leaf.flags();
            if !flags.contains(PageTableFlags::PRESENT) && flags.contains(PTE_SWAPPED) {
                // zram-swapped page: record the protection for its swap-in.
                let slot_addr = leaf.addr();
                let marker = if writable { flags & !PTE_SWAP_RO } else { flags | PTE_SWAP_RO };
                leaf.set_addr(slot_addr, marker);
                changed += 1;
            } else if flags.contains(PageTableFlags::PRESENT) && !flags.contains(PageTableFlags::HUGE_PAGE) {
                let frame = PhysFrame::containing_address(leaf.addr());
                // Keep the software bits (COW / page-cache ownership) and A/D.
                let mut new_flags = PageTableFlags::PRESENT
                    | PageTableFlags::USER_ACCESSIBLE
                    | PageTableFlags::NO_EXECUTE
                    | (flags
                        & (PTE_COW
                            | PTE_FILE
                            | PTE_SHARED_FILE
                            | PageTableFlags::ACCESSED
                            | PageTableFlags::DIRTY));
                // A frame shared with another address space or with the page
                // cache must stay read-only even when the range is made writable:
                // the write has to trap into the COW resolver for a private copy
                // (A-2). A COW page keeps its marker; a private file page gains
                // it. Only a private anonymous page or a MAP_SHARED file page
                // (whose writes are meant to reach the shared frame) gets WRITABLE.
                if writable {
                    if flags.contains(PTE_COW) {
                        // stays COW
                    } else if flags.contains(PTE_FILE) && !flags.contains(PTE_SHARED_FILE) {
                        new_flags |= PTE_COW;
                    } else {
                        new_flags |= PageTableFlags::WRITABLE;
                    }
                }
                leaf.set_frame(frame, new_flags);
                if pml4_phys == active {
                    x86_64::instructions::tlb::flush(page.start_address());
                }
                changed += 1;
            }
        }
        // No step past the last page: `Page + 1` at the top user page would
        // build the non-canonical 0x8000_0000_0000 and panic.
        if done < pages as u64 {
            page += 1;
        }
    }
    Ok(changed)
}

/// Tear down a user VA range AND return its private backing frames to the
/// allocator. This is the `munmap` teardown: unlike [`unmap_user_range`] (used for
/// SHM detach / guard-page enforcement, where the frames are shared or belong to
/// another owner and must NOT be freed), an anonymous `mmap`/heap region is backed
/// by private demand-zero frames with refcount 1, so clearing the leaf without
/// freeing the frame leaks it permanently (process-exit reclaim can no longer find
/// the orphaned frame). A malicious loop of `mmap`+touch+`munmap` would otherwise
/// exhaust physical RAM system-wide (availability DoS).
///
/// Only PRESENT leaves outside the shared framebuffer/SHM/vDSO window are freed, via
/// the refcount-aware [`BootInfoFrameAllocator::deallocate_frame`] (so a COW-shared
/// frame is merely decref'd, and its double-free bitmap guard neutralizes any stray
/// alias). Not-present demand-zero markers carry no frame and are simply cleared.
pub fn unmap_and_reclaim_user_range(pml4_phys: PhysAddr, vaddr: u64, pages: usize) -> Result<usize, MapError> {
    if pages == 0 {
        return Ok(0);
    }
    // Never free frames in the shared window — those back the framebuffer (device
    // memory), SHM segments (refcounted separately), or the vDSO time page.
    const SHARED_LO: u64 = 0x0000_6000_0000_0000;
    const SHARED_HI: u64 = 0x0000_7000_0000_0000;

    let span = (pages as u64).checked_mul(0x1000).ok_or(MapError::InvalidRange)?;
    let end = vaddr.checked_add(span).ok_or(MapError::InvalidRange)?;
    if vaddr == 0 || vaddr % 0x1000 != 0 || end > USER_VADDR_TOP {
        return Err(MapError::InvalidRange);
    }
    let phys_off = PHYSICAL_MEMORY_OFFSET.load(Ordering::SeqCst);
    if phys_off == 0 {
        return Err(MapError::RuntimeNotInitialized);
    }

    // Phase 1 (allocator lock held): clear the leaves, collecting the frames
    // to free. Nothing is freed yet — another CPU running a thread of this
    // process may still hold a TLB entry for these pages.
    let mut to_free: Vec<PhysFrame> = Vec::new();
    let mut freed = 0usize;
    {
        let mut alloc_guard = RUNTIME_FRAME_ALLOCATOR.lock();
        let _ = alloc_guard.as_mut().ok_or(MapError::RuntimeNotInitialized)?;
        let pml4 = unsafe { page_table_from_phys_mut(phys_off, pml4_phys) };
        let active = x86_64::registers::control::Cr3::read().0.start_address();
        let mut page = Page::<Size4KiB>::containing_address(VirtAddr::new(vaddr));
        let mut done: u64 = 0;
        while done < pages as u64 {
            let gap = pages_without_leaf(pml4, page, phys_off);
            if gap > 1 {
                done = done.saturating_add(gap);
                if done < pages as u64 {
                    page = Page::containing_address(VirtAddr::new(vaddr + done * 0x1000));
                }
                continue;
            }
            done += 1;
            let va = page.start_address().as_u64();
            if let Ok(leaf) = user_leaf_entry_mut(pml4, page, phys_off) {
                if let Some(orig) = release_swap_marker(leaf, pml4_phys) {
                    to_free.push(PhysFrame::containing_address(PhysAddr::new(orig)));
                }
                let flags = leaf.flags();
                if flags.contains(PageTableFlags::PRESENT)
                    && !flags.contains(PageTableFlags::HUGE_PAGE)
                    && !(SHARED_LO..SHARED_HI).contains(&va)
                {
                    to_free.push(PhysFrame::containing_address(leaf.addr()));
                    leaf.set_unused();
                    freed += 1;
                } else {
                    // Demand-zero marker / shared / huge leaf: just clear the entry.
                    leaf.set_unused();
                }
                if pml4_phys == active {
                    x86_64::instructions::tlb::flush(page.start_address());
                }
            }
            if done < pages as u64 {
                page += 1;
            }
        }
    }
    // Phase 2 (no lock held — a target CPU may be spinning on the allocator
    // lock with interrupts off): every other CPU drops its stale entries.
    crate::kernel::smp::shootdown_as(pml4_phys.as_u64());
    // Phase 3: only now can the frames be reused.
    if !to_free.is_empty() {
        let mut alloc_guard = RUNTIME_FRAME_ALLOCATOR.lock();
        let alloc = alloc_guard.as_mut().ok_or(MapError::RuntimeNotInitialized)?;
        for f in to_free {
            // Refcount-aware: decrements a COW-shared frame, only actually
            // reclaims at the last reference; the double-free guard rejects a
            // frame still owned elsewhere.
            alloc.deallocate_frame(f);
        }
    }
    acct::uncharge(pml4_phys.as_u64(), freed as u64);
    Ok(freed)
}

/// R5 — recursive helper for [`fork_copy_address_space`]. Walks the PARENT's page
/// table at `parent_phys` (this level) and replicates its private user mappings
/// into `child_pml4`. Only user sub-tables (`PRESENT | USER_ACCESSIBLE`) are
/// descended, so the kernel's supervisor entries — already seeded into the child by
/// `allocate_process_page_table` — are left untouched. At the leaf level a present
/// user data page is **eagerly copied** (new frame + 4 KiB byte copy), and a
/// not-present demand-zero marker (`BIT_9`) is replicated as a marker so the child
/// keeps the parent's lazy stack/heap growth. The SHARED window (framebuffer / MMIO
/// / SHM / vDSO) is skipped — the child does not inherit device mappings (the caller
/// re-maps the vDSO).
fn fork_copy_walk(
    parent_phys: PhysAddr,
    level: u8,
    va_base: u64,
    phys_off: u64,
    child_pml4: &mut PageTable,
    alloc: &mut BootInfoFrameAllocator,
    copied: &mut usize,
    shared: &mut usize,
) -> Result<(), MapError> {
    const SHARED_LO: u64 = 0x0000_6000_0000_0000;
    const SHARED_HI: u64 = 0x0000_7000_0000_0000;
    let shift: u64 = match level {
        4 => 39,
        3 => 30,
        2 => 21,
        _ => 12,
    };
    // Mutable view of the parent table: writable leaves are downgraded in place to
    // read-only + COW so the parent also faults on its next write to a shared page.
    let parent = unsafe { page_table_from_phys_mut(phys_off, parent_phys) };
    for i in 0..512usize {
        let flags = parent[i].flags();
        let frame_addr = parent[i].addr();
        let present = flags.contains(PageTableFlags::PRESENT);
        let user = flags.contains(PageTableFlags::USER_ACCESSIBLE);
        let huge = flags.contains(PageTableFlags::HUGE_PAGE);
        let va = va_base | ((i as u64) << shift);
        // Low (user) half only — the high half is the kernel's.
        if va >= 0x0000_8000_0000_0000 {
            continue;
        }
        if level > 1 {
            // Descend only into private user sub-tables; skip kernel (supervisor)
            // entries and conservative huge-page mappings.
            if present && user && !huge {
                fork_copy_walk(
                    frame_addr, level - 1, va, phys_off, child_pml4, alloc, copied, shared,
                )?;
            }
            continue;
        }
        // Leaf level. Never duplicate device / shared frames.
        if (SHARED_LO..SHARED_HI).contains(&va) {
            continue;
        }
        let page = Page::<Size4KiB>::containing_address(VirtAddr::new(va));
        let mut flags = flags;
        let mut present = present;
        let mut user = user;
        if !present && flags.contains(PTE_SWAPPED) {
            // zram-swapped page: the child shares the compressed slot. A slot whose
            // swap-out has not committed yet is cancelled — the parent gets its
            // frame back and the page is handled as resident below.
            let slot = (frame_addr.as_u64() >> 12) as u32;
            match zram::fork_ref(slot) {
                Ok(()) => {
                    ensure_private_user_page_path(child_pml4, page, phys_off, alloc)?;
                    let leaf = user_leaf_entry_mut(child_pml4, page, phys_off)?;
                    leaf.set_addr(frame_addr, flags);
                    acct::swapped_delta(child_pml4_phys(child_pml4, phys_off), 1);
                    continue;
                }
                Err(Some(orig)) => {
                    let rf = zram::restore_flags(flags);
                    parent[i].set_frame(PhysFrame::containing_address(PhysAddr::new(orig)), rf);
                    flags = rf;
                    present = true;
                    user = true;
                }
                Err(None) => {
                    parent[i].set_unused(); // dangling marker — drop it
                    continue;
                }
            }
        }
        let frame_addr = parent[i].addr();
        if present && user && !huge {
            if flags.contains(PTE_FILE) || flags.contains(PTE_COW) {
                // Page-cache page (shared or private) or an already-COW page: the
                // child maps the same frame with the same protection. A MAP_SHARED
                // page stays writable+shared in both; a private one stays
                // read-only/COW, so either side's first write takes a private copy.
                let frame = PhysFrame::containing_address(frame_addr);
                ensure_private_user_page_path(child_pml4, page, phys_off, alloc)?;
                let cleaf = user_leaf_entry_mut(child_pml4, page, phys_off)?;
                cleaf.set_frame(frame, flags);
                frame_incref(frame_addr.as_u64());
                *shared += 1;
            } else if flags.contains(PageTableFlags::WRITABLE) {
                // COPY-ON-WRITE: share the frame between parent and child, both
                // read-only + COW-marked, and bump its refcount. A later write in
                // either process faults into the COW resolver, which makes a
                // private copy. The parent is downgraded IN PLACE and its TLB
                // flushed (its address space is active during fork).
                let cow_flags = (flags & !PageTableFlags::WRITABLE) | PTE_COW;
                let frame = PhysFrame::containing_address(frame_addr);
                ensure_private_user_page_path(child_pml4, page, phys_off, alloc)?;
                let cleaf = user_leaf_entry_mut(child_pml4, page, phys_off)?;
                cleaf.set_frame(frame, cow_flags);
                parent[i].set_frame(frame, cow_flags);
                x86_64::instructions::tlb::flush(VirtAddr::new(va));
                frame_incref(frame_addr.as_u64());
                *shared += 1;
            } else {
                // Read-only private page (code / rodata): eager-copy it. Sharing it
                // COW would make a write turn it writable (breaking W^X); leaving it
                // un-marked means a write still segfaults, as it must.
                let new_frame = alloc
                    .allocate_frame()
                    .ok_or(MapError::FrameAllocationFailed)?;
                MEMORY_STATS.record_frame_allocation();
                unsafe {
                    let src = phys_to_virt(phys_off, frame_addr).as_ptr::<u8>();
                    let dst =
                        phys_to_virt(phys_off, new_frame.start_address()).as_mut_ptr::<u8>();
                    core::ptr::copy_nonoverlapping(src, dst, 4096);
                }
                ensure_private_user_page_path(child_pml4, page, phys_off, alloc)?;
                let leaf = user_leaf_entry_mut(child_pml4, page, phys_off)?;
                leaf.set_frame(new_frame, flags);
                *copied += 1;
            }
        } else if !present && flags.contains(PTE_DEMAND_ZERO) {
            // Replicate the parent's lazy demand-zero marker (stack/heap growth).
            ensure_private_user_page_path(child_pml4, page, phys_off, alloc)?;
            let leaf = user_leaf_entry_mut(child_pml4, page, phys_off)?;
            leaf.set_addr(PhysAddr::new(0), PTE_DEMAND_ZERO);
        }
    }
    Ok(())
}

/// Physical address of a PML4 given a reference into the physical-memory window.
fn child_pml4_phys(t: &PageTable, phys_off: u64) -> u64 {
    (t as *const PageTable as u64).wrapping_sub(phys_off)
}

/// Resolve a copy-on-write write fault (USER write to a present, read-only
/// `PTE_COW` page): give the faulting process a private writable copy (or, when
/// it is the last sharer, just make the page writable). Returns true if handled.
/// See [`handle_user_fault`] for the variant that also reports OOM.
pub fn try_cow_fault(pml4_phys: PhysAddr, vaddr: u64) -> bool {
    fault::cow(pml4_phys, vaddr, true) == FaultOutcome::Handled
}

/// R5 — copy-on-write `fork`: replicate the parent's PRIVATE user address space into
/// the child's freshly allocated (kernel-seeded) PML4. Writable pages are SHARED
/// read-only + COW-marked in both processes (refcount bumped) — copied lazily by
/// `try_cow_fault` on the first write; read-only pages (code/rodata) are eager-copied
/// so a write to them still segfaults (W^X); demand-zero markers are replicated. The
/// SHARED window (fb/MMIO/SHM/vDSO) is not duplicated. Returns `(cow_shared, copied)`.
/// Runs entirely under the `RUNTIME_FRAME_ALLOCATOR` lock — the address-space
/// serialization lock — so neither table can be mutated concurrently.
/// Returns `(cow_shared_pages, eager_copied_pages)`.
pub fn fork_copy_address_space(
    parent_pml4: PhysAddr,
    child_pml4: PhysAddr,
) -> Result<(usize, usize), MapError> {
    let phys_off = PHYSICAL_MEMORY_OFFSET.load(Ordering::SeqCst);
    if phys_off == 0 {
        return Err(MapError::RuntimeNotInitialized);
    }
    let mut guard = RUNTIME_FRAME_ALLOCATOR.lock();
    let alloc = guard.as_mut().ok_or(MapError::RuntimeNotInitialized)?;
    let child = unsafe { page_table_from_phys_mut(phys_off, child_pml4) };
    let mut copied = 0usize;
    let mut shared = 0usize;
    fork_copy_walk(parent_pml4, 4, 0, phys_off, child, alloc, &mut copied, &mut shared)?;
    Ok((shared, copied))
}

/// Handle a demand-zero page fault: if the faulting leaf is our not-present
/// `PTE_DEMAND_ZERO` marker, map a zeroed RW+NX+user frame and return true.
/// `may_block`: true for USER-mode faults (the interrupted ring-3 context holds no
/// kernel lock, so blocking on the frame allocator is safe); false for kernel
/// contexts, which spin a bounded time instead of deadlocking.
pub fn try_demand_zero(pml4_phys: PhysAddr, vaddr: u64, may_block: bool) -> bool {
    fault::demand_zero(pml4_phys, vaddr, may_block) == FaultOutcome::Handled
}

/// VMA-authoritative page-fault fallback for a not-present USER fault: resolves
/// file-backed, swapped and anonymous-region pages. Prefer [`handle_user_fault`],
/// which also reports out-of-memory / limit outcomes.
pub fn try_vma_fault(pml4_phys: PhysAddr, vaddr: u64, write: bool) -> bool {
    handle_user_fault(pml4_phys, vaddr, write, false) == FaultOutcome::Handled
}

/// Install demand-zero markers (not-present + `BIT_9`) for `pages` pages starting
/// at `start_va` in `pml4_phys`, so first touch is filled by `try_demand_zero`
/// (allocates+zeroes a frame, maps RW+NX+user). Used by `brk`/`mmap` to lazily
/// back a freshly-reserved anonymous range without eagerly consuming frames.
/// Leaves already mapped (present) are left untouched. Returns false on any
/// page-table-allocation error (partial install is harmless — unmarked pages just
/// fault normally and the syscall reports failure).
///
/// Markers are installed from the HIGHEST address downward. This is irrelevant for
/// `brk`/`mmap` (any order is correct), but it matters for the demand-paged stack
/// growth window: a stack grows DOWN from its base, so the pages nearest the base
/// are touched first. Installing top-down means a partial install under memory
/// pressure (a page-table frame allocation failing midway) leaves the LOW,
/// last-touched pages unmarked rather than the high, first-touched ones — so a
/// descending stack still gets contiguous demand-grow coverage from the base down
/// and a legitimate deep call chain is grown instead of being killed (-14).
pub fn install_demand_zero_range(pml4_phys: PhysAddr, start_va: u64, pages: usize) -> bool {
    let phys_off = PHYSICAL_MEMORY_OFFSET.load(Ordering::SeqCst);
    if phys_off == 0 {
        return false;
    }
    let mut guard = RUNTIME_FRAME_ALLOCATOR.lock();
    let alloc = match guard.as_mut() {
        Some(a) => a,
        None => return false,
    };
    let pml4 = unsafe { page_table_from_phys_mut(phys_off, pml4_phys) };
    for i in (0..pages).rev() {
        let va = start_va + (i as u64) * 4096;
        if va == 0 || va >= 0x0000_8000_0000_0000 {
            return false;
        }
        let page = Page::<Size4KiB>::containing_address(VirtAddr::new(va));
        if ensure_private_user_page_path(pml4, page, phys_off, alloc).is_err() {
            return false;
        }
        let leaf = match user_leaf_entry_mut(pml4, page, phys_off) {
            Ok(l) => l,
            Err(_) => return false,
        };
        // Only mark a truly-empty leaf — never clobber an already-present page.
        if leaf.is_unused() {
            leaf.set_addr(PhysAddr::new(0), PageTableFlags::BIT_9);
        }
    }
    true
}

/// A single loadable segment for [`map_user_image_in_pml4`].
pub struct UserImageSegment<'a> {
    pub vaddr: u64,
    pub data: &'a [u8],
    pub memsz: usize,
    pub flags: PageTableFlags,
}

/// Map a set of (possibly page-sharing) ELF `PT_LOAD` segments into a process
/// page table.
///
/// Unlike [`map_user_segment_in_pml4`], which maps one segment at a time and
/// rejects any page that is already present, this maps the whole image: each
/// physical page is allocated exactly once even when two segments straddle the
/// same page, and the page's protection flags are the union of every segment
/// that touches it (writable if any is writable, executable if any is
/// executable).  This matches how real toolchains lay out small static
/// binaries, where adjacent RX/RO/RW segments commonly share a page.
pub fn map_user_image_in_pml4(
    pml4_phys: PhysAddr,
    segments: &[UserImageSegment<'_>],
) -> Result<(), MapError> {
    use alloc::collections::BTreeMap;

    let phys_off = PHYSICAL_MEMORY_OFFSET.load(Ordering::SeqCst);
    if phys_off == 0 {
        return Err(MapError::RuntimeNotInitialized);
    }

    let mut alloc_guard = RUNTIME_FRAME_ALLOCATOR.lock();
    let frame_allocator = alloc_guard
        .as_mut()
        .ok_or(MapError::RuntimeNotInitialized)?;
    let pml4 = unsafe { page_table_from_phys_mut(phys_off, pml4_phys) };

    // page base vaddr -> (frame, accumulated protection flags)
    let mut pages: BTreeMap<u64, (PhysFrame, PageTableFlags)> = BTreeMap::new();

    // Pages that carry any *file* bytes must be mapped eagerly (so the bytes can be
    // copied in). Pages that are pure BSS (zero-fill, e.g. a program's big static
    // heap) are mapped LAZILY: a not-present "demand-zero" marker is installed and
    // the frame is allocated+zeroed only on first touch (page-fault). This makes
    // spawning a large-BSS process (e.g. the 8 MiB GUI heap) cheap — no multi-MB
    // memset at load — and the process only pays for the heap it actually uses.
    let mut file_pages: alloc::collections::BTreeSet<u64> = alloc::collections::BTreeSet::new();
    for seg in segments {
        if seg.data.is_empty() {
            continue;
        }
        // Compute the last file-backed byte with CHECKED arithmetic and bound it to
        // the user half BEFORE constructing a VirtAddr. `seg.vaddr + data.len() - 1`
        // is caller-controlled (a crafted ELF): an unchecked add can overflow, and a
        // non-canonical result would panic `VirtAddr::new` — a kernel panic (DoS)
        // reachable before the pass-1 validation below. This runs pass-1's guards
        // early for the file-page precompute.
        let last = seg
            .vaddr
            .checked_add((seg.data.len() as u64).saturating_sub(1))
            .ok_or(MapError::InvalidRange)?;
        if seg.vaddr == 0 || last >= 0x0000_8000_0000_0000 {
            return Err(MapError::InvalidRange);
        }
        let fp_start = Page::<Size4KiB>::containing_address(VirtAddr::new(seg.vaddr));
        let fp_end = Page::<Size4KiB>::containing_address(VirtAddr::new(last));
        for page in Page::range_inclusive(fp_start, fp_end) {
            file_pages.insert(page.start_address().as_u64());
        }
    }

    // Pass 1: allocate and map a frame for every covered page exactly once.
    for seg in segments {
        if seg.memsz == 0 {
            continue;
        }
        if seg.data.len() > seg.memsz {
            return Err(MapError::InvalidRange);
        }
        if seg.vaddr == 0 || seg.vaddr >= 0x0000_8000_0000_0000 {
            return Err(MapError::InvalidRange);
        }
        let end_u64 = seg
            .vaddr
            .checked_add(seg.memsz as u64 - 1)
            .ok_or(MapError::InvalidRange)?;
        if end_u64 >= 0x0000_8000_0000_0000 {
            return Err(MapError::InvalidRange);
        }

        let page_start = Page::<Size4KiB>::containing_address(VirtAddr::new(seg.vaddr));
        let page_end = Page::<Size4KiB>::containing_address(VirtAddr::new(end_u64));
        for page in Page::range_inclusive(page_start, page_end) {
            let base = page.start_address().as_u64();
            if let Some((_, flags)) = pages.get_mut(&base) {
                *flags = merge_user_flags(*flags, seg.flags);
                continue;
            }

            // Pure-BSS page → install a demand-zero marker (not present, BIT_9) and
            // skip allocation/zeroing; the page-fault handler fills it on first use.
            if !file_pages.contains(&base) {
                ensure_private_user_page_path(pml4, page, phys_off, frame_allocator)?;
                let leaf = user_leaf_entry_mut(pml4, page, phys_off)?;
                // Don't clobber a leaf that's already mapped (matches the file-page
                // path below): overwriting a live entry with a demand-zero marker
                // would silently drop an existing mapping/frame.
                if !leaf.is_unused() {
                    return Err(MapError::MappingFailed);
                }
                leaf.set_addr(PhysAddr::new(0), PageTableFlags::BIT_9);
                continue;
            }

            ensure_private_user_page_path(pml4, page, phys_off, frame_allocator)?;
            let frame = frame_allocator
                .allocate_frame()
                .ok_or(MapError::FrameAllocationFailed)?;
            let leaf = user_leaf_entry_mut(pml4, page, phys_off)?;
            if !leaf.is_unused() {
                return Err(MapError::MappingFailed);
            }
            // Map writable for now so segment bytes can be copied in; the final
            // protection is applied in pass 3.
            leaf.set_frame(
                frame,
                PageTableFlags::PRESENT
                    | PageTableFlags::USER_ACCESSIBLE
                    | PageTableFlags::WRITABLE,
            );

            // Zero the freshly mapped frame so no stale physical bytes leak and
            // any BSS tail is zero-initialized.
            let frame_virt =
                phys_to_virt(phys_off, frame.start_address()).as_mut_ptr::<u8>();
            unsafe {
                core::ptr::write_bytes(frame_virt, 0, 4096);
            }
            MEMORY_STATS.record_frame_allocation();
            pages.insert(base, (frame, seg.flags));
        }
    }

    // Pass 2: copy each segment's file bytes into the mapped frames. Pages are
    // never re-zeroed here, so segments sharing a page keep each other's bytes.
    for seg in segments {
        if seg.data.is_empty() {
            continue;
        }
        // checked: a crafted ELF with a huge filesz must not wrap the end address.
        let file_end = seg
            .vaddr
            .checked_add(seg.data.len() as u64)
            .ok_or(MapError::InvalidRange)?;
        let mut addr = seg.vaddr;
        while addr < file_end {
            let base = addr & !0xfff;
            let (frame, _) = pages.get(&base).ok_or(MapError::MappingFailed)?;
            let frame_virt =
                phys_to_virt(phys_off, frame.start_address()).as_mut_ptr::<u8>();
            let page_off = (addr - base) as usize;
            let chunk = core::cmp::min(4096 - page_off, (file_end - addr) as usize);
            let src_off = (addr - seg.vaddr) as usize;
            unsafe {
                core::ptr::copy_nonoverlapping(
                    seg.data.as_ptr().add(src_off),
                    frame_virt.add(page_off),
                    chunk,
                );
            }
            addr += chunk as u64;
        }
    }

    // Pass 3: apply the final per-page protection flags, enforcing W^X on every
    // installed leaf (defense in depth; merge_user_flags already prevents W+X on
    // shared pages, this also covers single-segment pages with bogus flags).
    for (base, (_frame, flags)) in &pages {
        let mut final_flags =
            *flags | PageTableFlags::PRESENT | PageTableFlags::USER_ACCESSIBLE;
        if !flags_are_wx_safe(final_flags) {
            crate::serial_println!(
                "[wx] enforcing NX on writable user page {:#x}",
                base
            );
            final_flags |= PageTableFlags::NO_EXECUTE;
        }
        let page = Page::<Size4KiB>::containing_address(VirtAddr::new(*base));
        let leaf = user_leaf_entry_mut(pml4, page, phys_off)?;
        leaf.set_flags(final_flags);
    }

    Ok(())
}

/// Combine the protection flags of two segments that share a page, enforcing a
/// strict **W^X** invariant: a page is writable if either segment is writable,
/// and executable if either is executable — but **never both at once**.
///
/// If a page would end up writable *and* executable (only possible when two
/// segments with conflicting permissions overlap a 4 KiB page — a linker
/// misconfiguration, since our scripts page-align segments), we resolve it the
/// security-safe way: keep it writable and force NO_EXECUTE. Attacker-writable
/// executable memory is the single most dangerous primitive, so we never grant
/// it. The collision is logged so the offending binary can be fixed.
fn merge_user_flags(a: PageTableFlags, b: PageTableFlags) -> PageTableFlags {
    let writable =
        a.contains(PageTableFlags::WRITABLE) || b.contains(PageTableFlags::WRITABLE);
    let mut no_execute =
        a.contains(PageTableFlags::NO_EXECUTE) && b.contains(PageTableFlags::NO_EXECUTE);

    if writable && !no_execute {
        // Would be W+X — forbidden. Drop execute, keep the page non-executable.
        crate::serial_println!(
            "[wx] W^X violation: page requested writable+executable; forcing NX"
        );
        no_execute = true;
    }

    let mut flags = PageTableFlags::PRESENT | PageTableFlags::USER_ACCESSIBLE;
    if writable {
        flags |= PageTableFlags::WRITABLE;
    }
    if no_execute {
        flags |= PageTableFlags::NO_EXECUTE;
    }
    flags
}

/// Assert the W^X invariant for a finalized user page's flags. Returns true if
/// the page is safe (not simultaneously writable and executable).
fn flags_are_wx_safe(flags: PageTableFlags) -> bool {
    let writable = flags.contains(PageTableFlags::WRITABLE);
    let executable = !flags.contains(PageTableFlags::NO_EXECUTE);
    !(writable && executable)
}

/// R5-P2 — an owning handle to a process's private virtual address space (its PML4).
///
/// This is the typed surface for the address-space lifecycle: `new` allocates a
/// private PML4 (kernel entries seeded supervisor-only), the `map_*`/`unmap`/
/// `install_demand_zero`/`fork_from` methods mutate it, and `destroy` tears it down.
/// It replaces threading a bare `pml4_phys: PhysAddr` through the flat mapping-function
/// set, so "which address space am I acting on" is carried by a value rather than a
/// loose integer. The methods delegate to the underlying primitives, which serialize
/// every page-table mutation under the `RUNTIME_FRAME_ALLOCATOR` lock (the de-facto
/// address-space lock) — so the `&'static mut PageTable` references they mint are
/// mutually exclusive.
///
/// Ownership note: an `AddressSpace` does **not** free on `Drop` — teardown is the
/// explicit `destroy`, which must be sequenced against the active CR3 and the
/// scheduler (see `protection::destroy_address_space`). The record of truth for a
/// live process remains the PCB's `page_table_phys`; `from_phys` makes a transient
/// handle to act on it (the borrowed-view call sites in SHM / mmap still use the free
/// functions directly and will migrate to this onto incrementally).
#[derive(Clone, Copy)]
pub struct AddressSpace {
    pml4: PhysAddr,
}

impl AddressSpace {
    /// Allocate a fresh process address space (private PML4, kernel entries seeded).
    pub fn new() -> Result<Self, MapError> {
        Ok(Self {
            pml4: allocate_process_page_table()?,
        })
    }

    /// Wrap an existing PML4 (e.g. read from a PCB) to act on it. This is a borrowed
    /// view: constructing one does not allocate; only `destroy` frees.
    pub fn from_phys(pml4: PhysAddr) -> Self {
        Self { pml4 }
    }

    /// Physical address of the PML4 — to record in the PCB or load into CR3.
    pub fn pml4_phys(&self) -> PhysAddr {
        self.pml4
    }

    /// Map a validated multi-segment user ELF image (W^X-merged).
    pub fn map_image(&self, segments: &[UserImageSegment<'_>]) -> Result<(), MapError> {
        map_user_image_in_pml4(self.pml4, segments)
    }

    /// Map shared / anonymous frames at `vaddr` (NX).
    pub fn map_frames(&self, vaddr: u64, frames: &[PhysFrame]) -> Result<(), MapError> {
        map_frames_in_pml4(self.pml4, vaddr, frames)
    }

    /// Unmap `pages` 4 KiB pages starting at `vaddr`.
    pub fn unmap(&self, vaddr: u64, pages: usize) -> Result<(), MapError> {
        unmap_user_range(self.pml4, vaddr, pages)
    }

    /// Install demand-zero markers (lazy stack / heap growth) for `pages` pages.
    pub fn install_demand_zero(&self, start_va: u64, pages: usize) -> bool {
        install_demand_zero_range(self.pml4, start_va, pages)
    }

    /// Populate THIS (freshly allocated) child space from `parent`, copy-on-write.
    /// Returns `(cow_shared, eager_copied)`.
    pub fn fork_from(&self, parent: &AddressSpace) -> Result<(usize, usize), MapError> {
        fork_copy_address_space(parent.pml4, self.pml4)
    }

    /// Tear down: free the private leaf frames + page tables. Consumes the handle.
    /// Returns the number of frames freed. (Decrements refcounts; shared/COW frames
    /// are released only when their last owner is destroyed.)
    pub fn destroy(self) -> usize {
        free_user_address_space(self.pml4)
    }
}

/// Allocate a fresh level-4 page table for a new user process.
///
/// The new PML4 starts with the boot/kernel mappings installed
/// supervisor-only.  User mappings then get private page-table paths lazily as
/// ELF segments, heap, and stack pages are mapped into this process.
///
/// Returns the physical address of the new PML4.
pub fn allocate_process_page_table() -> Result<PhysAddr, MapError> {
    let phys_off = PHYSICAL_MEMORY_OFFSET.load(Ordering::SeqCst);
    if phys_off == 0 {
        return Err(MapError::RuntimeNotInitialized);
    }

    let mut alloc_guard = RUNTIME_FRAME_ALLOCATOR.lock();
    let allocator = alloc_guard.as_mut().ok_or(MapError::RuntimeNotInitialized)?;

    let frame = allocator
        .allocate_frame()
        .ok_or(MapError::FrameAllocationFailed)?;
    MEMORY_STATS.record_frame_allocation();

    let new_pml4 = unsafe { page_table_from_phys_mut(phys_off, frame.start_address()) };

    // Zero the new PML4.
    for entry in new_pml4.iter_mut() {
        entry.set_unused();
    }

    // Copy from the boot/kernel PML4, not whichever process CR3 happens to be
    // active while the loader runs.
    let kernel_pml4_phys = KERNEL_PML4_PHYS.load(Ordering::SeqCst);
    if kernel_pml4_phys == 0 {
        return Err(MapError::RuntimeNotInitialized);
    }
    let cur_pml4: &PageTable =
        unsafe { &*(phys_to_virt(phys_off, PhysAddr::new(kernel_pml4_phys)).as_ptr()) };

    copy_entries_as_supervisor(cur_pml4, new_pml4);

    Ok(frame.start_address())
}

/// Reclaim a dead process's USER address space: every process-private page-table
/// frame (PDPT/PD/PT under the user half + the PML4 itself) and every private leaf
/// frame (image / .bss / heap / stack / mmap), returning them to the frame
/// allocator. This is what stops a process spawn from permanently leaking its
/// frames.
///
/// SAFETY / correctness invariants:
/// - The caller MUST NOT be running on `pml4_phys` as the active CR3 (freeing the
///   live page tables would fault). `destroy_address_space` switches to the kernel
///   address space first.
/// - Only the USER half (PML4 entries 0..256) is walked; kernel entries (256..512)
///   are SHARED (copied from the kernel PML4) and are never touched.
/// - SHARED leaf frames are skipped, never freed: the framebuffer + SHM windows
///   live in `[0x6000.., 0x7000..)` (the framebuffer is device memory; SHM frames
///   are refcounted separately). Freeing those would be catastrophic / a UAF.
/// - Huge-page leaves are skipped (not freed, not recursed) — conservative.
/// Must NEVER be called with the kernel PML4 (the caller guards that).
/// Recursively free a process-private page-table subtree by comparing it against
/// the kernel's table at the same slot. A frame is freed ONLY when it is present
/// in the process but absent-or-different in the kernel — i.e. genuinely
/// process-private. Anything physically identical to a kernel mapping (the
/// low-half kernel identity map, the kernel stack, the higher-half kernel) is
/// shared and is never touched. `level`: 4=PML4 … 1=PT.
fn free_private_table(
    table_phys: PhysAddr,
    kern_table_phys: Option<PhysAddr>,
    level: u8,
    va_base: u64,
    phys_off: u64,
    alloc: &mut BootInfoFrameAllocator,
    freed: &mut usize,
    dying_as: u32,
) {
    // Framebuffer + SHM leaf frames are shared/device memory; never free them even
    // if they look process-private (they're mapped per-process but back shared RAM
    // / MMIO that another process or the SHM refcount still owns).
    const SHARED_LO: u64 = 0x0000_6000_0000_0000;
    const SHARED_HI: u64 = 0x0000_7000_0000_0000;
    let shift = match level {
        4 => 39,
        3 => 30,
        2 => 21,
        _ => 12,
    };
    let table = unsafe { page_table_from_phys(phys_off, table_phys) };
    let kern = kern_table_phys.map(|p| unsafe { page_table_from_phys(phys_off, p) });
    for i in 0..512usize {
        let e = &table[i];
        if !e.flags().contains(PageTableFlags::PRESENT) {
            // A zram-swapped page: release its compressed slot.
            if level == 1 {
                let dying_pml4 = PhysAddr::new(dying_as as u64 * 4096);
                if let Some(orig) = release_swap_marker(e, dying_pml4) {
                    alloc.deallocate_frame(PhysFrame::containing_address(PhysAddr::new(orig)));
                }
            }
            continue;
        }
        // Shared with the kernel (identical physical target)? Never touch it.
        if let Some(k) = kern {
            let ke = &k[i];
            if ke.flags().contains(PageTableFlags::PRESENT) && ke.addr() == e.addr() {
                continue;
            }
        }
        let va = va_base | ((i as u64) << shift);
        let huge = e.flags().contains(PageTableFlags::HUGE_PAGE);
        if level == 1 || huge {
            // Leaf frame. Skip huge pages (a huge leaf is many contiguous frames —
            // not safe to hand back one 4 KiB frame at a time) and the shared
            // fb/SHM window; free everything else (image / heap / stack / mmap).
            if !huge && !(SHARED_LO..SHARED_HI).contains(&va) {
                if e.flags().contains(PageTableFlags::BIT_10) {
                    // R5 COW-shared frame (still un-written since fork). Its refcount
                    // is the number of address spaces sharing it, so `deallocate_frame`
                    // just DECREMENTS here and returns the frame to the allocator only
                    // when the LAST sharer is torn down — sound by refcount, not the
                    // owner heuristic below (which assumes a single owner).
                    alloc.deallocate_frame(PhysFrame::containing_address(e.addr()));
                    *freed += 1;
                } else {
                    // OWNERSHIP CHECK: this leaf is mapped in the dying AS and we're about
                    // to free it. If a DIFFERENT live AS is the recorded owner of this same
                    // physical frame, the frame was aliased into two processes — freeing it
                    // here would hand RAM still live in another address space back to the
                    // allocator (a use-after-free / double-owner, the root of the
                    // cross-process heap corruption). Do NOT free it: leak it (recovered on
                    // that other AS's own teardown) rather than corrupt a live process.
                    let f_idx = (e.addr().as_u64() / 4096) as usize;
                    let aliased = if let Some(slot) = owner_slot(f_idx) {
                        let owner = slot.load(Ordering::Relaxed);
                        if owner != 0 && owner != dying_as {
                            crate::serial_println!(
                                "[mem] ALIAS(reclaim): frame {:#x} (va {:#x}) owned by AS#{} NOT freed during reclaim of AS#{} — frame is mapped in another live address space (leaked, not double-handed-out)",
                                e.addr().as_u64(), va, owner, dying_as
                            );
                            true
                        } else {
                            false
                        }
                    } else {
                        false
                    };
                    if !aliased {
                        alloc.deallocate_frame(PhysFrame::containing_address(e.addr()));
                        *freed += 1;
                    }
                }
            }
        } else {
            // Process-private intermediate table: recurse (comparing against the
            // kernel's sub-table if it has one), then free this table's own frame.
            let kern_sub = kern.and_then(|k| {
                let ke = &k[i];
                if ke.flags().contains(PageTableFlags::PRESENT)
                    && !ke.flags().contains(PageTableFlags::HUGE_PAGE)
                {
                    Some(ke.addr())
                } else {
                    None
                }
            });
            free_private_table(e.addr(), kern_sub, level - 1, va, phys_off, alloc, freed, dying_as);
            alloc.deallocate_frame(PhysFrame::containing_address(e.addr()));
            *freed += 1;
        }
    }
}

/// Count a process's PRIVATE resident leaf frames (image/heap/stack/mmap) by the
/// same lockstep-vs-kernel walk used for reclaim — for the task manager's
/// per-process memory. Read-only; shared (kernel/fb/SHM) and huge pages excluded.
fn count_private_table(
    table_phys: PhysAddr,
    kern_table_phys: Option<PhysAddr>,
    level: u8,
    va_base: u64,
    phys_off: u64,
) -> usize {
    const SHARED_LO: u64 = 0x0000_6000_0000_0000;
    const SHARED_HI: u64 = 0x0000_7000_0000_0000;
    let shift = match level { 4 => 39, 3 => 30, 2 => 21, _ => 12 };
    let table = unsafe { page_table_from_phys(phys_off, table_phys) };
    let kern = kern_table_phys.map(|p| unsafe { page_table_from_phys(phys_off, p) });
    let mut count = 0usize;
    for i in 0..512usize {
        let e = &table[i];
        if !e.flags().contains(PageTableFlags::PRESENT) {
            continue;
        }
        if let Some(k) = kern {
            let ke = &k[i];
            if ke.flags().contains(PageTableFlags::PRESENT) && ke.addr() == e.addr() {
                continue;
            }
        }
        let va = va_base | ((i as u64) << shift);
        let huge = e.flags().contains(PageTableFlags::HUGE_PAGE);
        if level == 1 || huge {
            if !huge && !(SHARED_LO..SHARED_HI).contains(&va) {
                count += 1;
            }
        } else {
            let kern_sub = kern.and_then(|k| {
                let ke = &k[i];
                if ke.flags().contains(PageTableFlags::PRESENT)
                    && !ke.flags().contains(PageTableFlags::HUGE_PAGE)
                {
                    Some(ke.addr())
                } else {
                    None
                }
            });
            count += count_private_table(e.addr(), kern_sub, level - 1, va, phys_off);
        }
    }
    count
}

/// Resident private 4 KiB frame count for a process (0 if unavailable).
pub fn count_user_frames(pml4_phys: PhysAddr) -> usize {
    let phys_off = PHYSICAL_MEMORY_OFFSET.load(Ordering::SeqCst);
    let kernel_pml4 = KERNEL_PML4_PHYS.load(Ordering::SeqCst);
    if phys_off == 0 || kernel_pml4 == 0 || pml4_phys.as_u64() == kernel_pml4 {
        return 0;
    }
    count_private_table(pml4_phys, Some(PhysAddr::new(kernel_pml4)), 4, 0, phys_off)
}

/// Resident pages of an address space: the accounting figure when known,
/// otherwise one locked page-table walk (which then seeds the accounting).
pub fn resident_pages(pml4_phys: PhysAddr) -> u64 {
    if let Some(r) = acct::rss_if_known(pml4_phys.as_u64()) {
        return r;
    }
    let _g = RUNTIME_FRAME_ALLOCATOR.lock();
    let n = count_user_frames(pml4_phys) as u64;
    acct::seed(pml4_phys.as_u64(), n);
    n
}

/// Returns the number of 4 KiB frames reclaimed.
pub fn free_user_address_space(pml4_phys: PhysAddr) -> usize {
    let phys_off = PHYSICAL_MEMORY_OFFSET.load(Ordering::SeqCst);
    if phys_off == 0 {
        return 0;
    }
    let kernel_pml4 = KERNEL_PML4_PHYS.load(Ordering::SeqCst);
    if kernel_pml4 == 0 || pml4_phys.as_u64() == kernel_pml4 {
        return 0; // never reclaim the kernel's own address space
    }

    // LIFECYCLE GUARD: never free the address space that is live on THIS CPU's CR3.
    // Doing so would unmap-then-recycle the very page tables we are executing on (a
    // self-inflicted use-after-free). The caller (destroy_address_space) switches to
    // the kernel PML4 first; this is the defense-in-depth backstop if it didn't.
    //
    // SMP note: APs never load a user CR3 — `ap_main` parks in an idle HLT loop on
    // the kernel address space and the scheduler dispatches user tasks only on the
    // BSP (see kernel::smp). So no *other* CPU can be running on, or hold TLB entries
    // for, the address space being torn down, and no cross-CPU TLB shootdown is
    // required. If APs are ever given a user run-queue, this invariant breaks and a
    // shootdown IPI must be added here before the frames are recycled.
    let active = x86_64::registers::control::Cr3::read().0.start_address();
    if active == pml4_phys {
        crate::serial_println!(
            "[mem] REFUSING to free address space {:#x} — it is live on the current CPU's CR3 (switch away first)",
            pml4_phys.as_u64()
        );
        return 0;
    }

    let mut guard = RUNTIME_FRAME_ALLOCATOR.lock();
    let alloc = match guard.as_mut() {
        Some(a) => a,
        None => return 0,
    };
    let mut freed = 0usize;
    let dying_as = (pml4_phys.as_u64() / 4096) as u32;
    free_private_table(pml4_phys, Some(PhysAddr::new(kernel_pml4)), 4, 0, phys_off, alloc, &mut freed, dying_as);
    // The PML4 frame may be reused by another process: drop its accounting
    // before the frame can be handed out again.
    acct::forget(pml4_phys.as_u64());
    // The process's PML4 frame itself is private — free it last.
    alloc.deallocate_frame(PhysFrame::containing_address(pml4_phys));
    drop(guard);
    // NOTE: no TLB shootdown here. This function frees ONLY private frames (shared
    // fb/SHM frames are skipped), so the only CPU that ever had them in its TLB is
    // the one that executed this address space — and that CPU drops them when it
    // switches to the kernel address space (a CR3 reload flushes the TLB) before the
    // teardown runs (same-CPU exit) or as part of the cross-CPU deschedule (R1-M4c).
    // A broadcast shootdown while holding this lock would deadlock against a CPU
    // waiting on the allocator with interrupts disabled (e.g. in a page fault).
    freed + 1
}

/// Collect the pages of `[vaddr, vaddr + pages*4K)` that are MAP_SHARED file
/// pages with the hardware dirty bit set — i.e. written through this mapping —
/// as page offsets from `vaddr`. The dirty bits are left set (so a later harvest
/// still sees them; writing back an unchanged page is harmless).
pub fn harvest_dirty_shared(pml4_phys: PhysAddr, vaddr: u64, pages: usize, block: bool) -> Vec<u64> {
    let mut out = Vec::new();
    let phys_off = PHYSICAL_MEMORY_OFFSET.load(Ordering::SeqCst);
    if phys_off == 0 || pages == 0 || vaddr == 0 || vaddr % 4096 != 0 {
        return out;
    }
    let end = match vaddr.checked_add(pages as u64 * 4096) {
        Some(e) if e <= USER_VADDR_TOP => e,
        _ => return out,
    };
    let _guard = if block {
        RUNTIME_FRAME_ALLOCATOR.lock()
    } else {
        let mut g = None;
        for _ in 0..100_000 {
            if let Some(x) = RUNTIME_FRAME_ALLOCATOR.try_lock() {
                g = Some(x);
                break;
            }
            core::hint::spin_loop();
        }
        match g {
            Some(g) => g,
            None => return out,
        }
    };
    let pml4 = unsafe { page_table_from_phys_mut(phys_off, pml4_phys) };
    let mut va = vaddr;
    while va < end {
        let page = Page::<Size4KiB>::containing_address(VirtAddr::new(va));
        if let Ok(leaf) = user_leaf_entry_mut(pml4, page, phys_off) {
            let f = leaf.flags();
            if f.contains(PageTableFlags::PRESENT)
                && f.contains(PTE_FILE)
                && f.contains(PTE_SHARED_FILE)
                && f.contains(PageTableFlags::DIRTY)
            {
                out.push((va - vaddr) / 4096);
            }
        }
        va += 4096;
    }
    out
}

/// Switch the active address space to the given PML4 physical address.
///
/// # Safety
/// The supplied PML4 must be a valid page table that maps at least all
/// kernel-space virtual addresses so that interrupt handlers continue to work.
pub unsafe fn switch_address_space(pml4_phys: PhysAddr) {
    use x86_64::registers::control::{Cr3, Cr3Flags};
    let frame = PhysFrame::containing_address(pml4_phys);
    Cr3::write(frame, Cr3Flags::empty());
    crate::kernel::smp::note_active_as(pml4_phys.as_u64());
}

/// Memory information
#[derive(Debug, Clone, Copy)]
pub struct MemoryInfo {
    /// Total memory
    pub total: u64,
    /// Used memory
    pub used: u64,
    /// Free memory
    pub free: u64,
}

impl MemoryInfo {
    /// Empty statistics
    pub const fn empty() -> Self {
        MemoryInfo {
            total: 0,
            used: 0,
            free: 0,
        }
    }
}

/// Memory region information
#[derive(Debug, Clone, Copy)]
pub struct MemoryRegion {
    /// Start address
    pub start: u64,
    /// End address
    pub end: u64,
    /// Region type
    pub region_type: RegionType,
}

/// Memory region types
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RegionType {
    /// Usable
    Usable,
    /// Reserved
    Reserved,
    /// ACPI
    Acpi,
    /// Kernel
    Kernel,
    /// Heap
    Heap,
}

// ── Allocation-free stack string writer ──────────────────────────────────

/// A `core::fmt::Write` impl that writes into a fixed-size stack buffer.
/// Used by the OOM handler to format messages without allocating heap memory.
pub struct StackWriter<'a> {
    buf: &'a mut [u8],
    pos: usize,
}

impl<'a> StackWriter<'a> {
    pub fn new(buf: &'a mut [u8]) -> Self {
        StackWriter { buf, pos: 0 }
    }

    pub fn as_str(&self) -> &str {
        core::str::from_utf8(&self.buf[..self.pos]).unwrap_or("OOM")
    }

    pub fn pos(&self) -> usize {
        self.pos
    }
}

impl<'a> core::fmt::Write for StackWriter<'a> {
    fn write_str(&mut self, s: &str) -> core::fmt::Result {
        let bytes = s.as_bytes();
        let space = self.buf.len() - self.pos;
        let to_copy = bytes.len().min(space);
        self.buf[self.pos..self.pos + to_copy].copy_from_slice(&bytes[..to_copy]);
        self.pos += to_copy;
        Ok(())
    }
}
