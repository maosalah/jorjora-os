//! Memory Protection Module
//!
//! Provides guard pages, memory regions, and protection mechanisms.

use x86_64::structures::paging::PageTableFlags;
use x86_64::VirtAddr;
use alloc::vec::Vec;
use alloc::collections::BTreeMap;
use spin::Mutex;
use lazy_static::lazy_static;

use crate::kernel::scheduler::ProcessId;

// ============================================================
// Memory Region Types
// ============================================================

/// Memory region type
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RegionType {
    /// Executable code
    Code,
    /// Read-only data (constants, .rodata)
    ReadOnlyData,
    /// Read-write data (.data, .bss)
    Data,
    /// Heap
    Heap,
    /// Stack
    Stack,
    /// Memory-mapped file
    MappedFile,
    /// Shared memory
    Shared,
    /// Anonymous private mapping (`mmap`)
    Anonymous,
    /// Guard page (no access)
    Guard,
    /// Kernel memory
    Kernel,
}

/// Memory protection flags
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ProtectionFlags(u8);

impl ProtectionFlags {
    pub const NONE: ProtectionFlags = ProtectionFlags(0);
    pub const READ: u8 = 1 << 0;
    pub const WRITE: u8 = 1 << 1;
    pub const EXEC: u8 = 1 << 2;
    pub const USER: u8 = 1 << 3;
    
    pub const R: ProtectionFlags = ProtectionFlags(Self::READ);
    pub const RW: ProtectionFlags = ProtectionFlags(Self::READ | Self::WRITE);
    pub const RX: ProtectionFlags = ProtectionFlags(Self::READ | Self::EXEC);
    pub const RWX: ProtectionFlags = ProtectionFlags(Self::READ | Self::WRITE | Self::EXEC);
    
    pub fn new(flags: u8) -> Self {
        ProtectionFlags(flags)
    }

    pub fn bits(self) -> u8 { self.0 }
    
    pub fn is_readable(self) -> bool { (self.0 & Self::READ) != 0 }
    pub fn is_writable(self) -> bool { (self.0 & Self::WRITE) != 0 }
    pub fn is_executable(self) -> bool { (self.0 & Self::EXEC) != 0 }
    pub fn is_user(self) -> bool { (self.0 & Self::USER) != 0 }
    
    /// Convert to x86_64 page table flags.
    ///
    /// Two security invariants are enforced here rather than trusted from the
    /// caller's bits:
    ///  - **No-access / guard pages are non-present.** On x86 the absence of
    ///    `WRITABLE` does NOT prevent *reading*, so a "NONE" protection that still
    ///    set `PRESENT` would be a readable page. A non-readable region must have no
    ///    `PRESENT` bit at all, so any access faults.
    ///  - **W^X.** A writable page is always `NO_EXECUTE`. We never emit a
    ///    writable+executable mapping even if the caller requested `RWX` — that is
    ///    the single most dangerous primitive (write shellcode, then run it).
    pub fn to_page_flags(self) -> PageTableFlags {
        // Not readable ⇒ guard / no-access ⇒ non-present (every access faults).
        if !self.is_readable() {
            return PageTableFlags::empty();
        }

        let mut flags = PageTableFlags::PRESENT;

        let writable = self.is_writable();
        if writable {
            flags |= PageTableFlags::WRITABLE;
        }
        // W^X: executable only when NOT writable; otherwise force NX.
        if !self.is_executable() || writable {
            flags |= PageTableFlags::NO_EXECUTE;
        }
        if self.is_user() {
            flags |= PageTableFlags::USER_ACCESSIBLE;
        }

        flags
    }
}

// ============================================================
// Memory Region
// ============================================================

/// Backing of a memory-mapped file region (`mmap` with a file descriptor).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FileBacking {
    /// Page-cache key: the file's canonical VFS path.
    pub key: alloc::string::String,
    /// File offset that corresponds to the region's `start` (page-aligned).
    pub offset: u64,
    /// MAP_SHARED (writes reach the file) vs MAP_PRIVATE (copy-on-write).
    pub shared: bool,
    /// The descriptor was opened for writing (gates PROT_WRITE on MAP_SHARED).
    pub fd_writable: bool,
}

/// A contiguous region of virtual memory
#[derive(Debug, Clone)]
pub struct MemoryRegion {
    /// Starting virtual address
    pub start: VirtAddr,
    /// Size in bytes
    pub size: usize,
    /// Region type
    pub region_type: RegionType,
    /// Protection flags
    pub protection: ProtectionFlags,
    /// Is this region allocated?
    pub allocated: bool,
    /// File backing for `RegionType::MappedFile` regions.
    pub file: Option<FileBacking>,
}

impl MemoryRegion {
    pub fn new(start: VirtAddr, size: usize, region_type: RegionType, protection: ProtectionFlags) -> Self {
        MemoryRegion {
            start,
            size,
            region_type,
            protection,
            allocated: true,
            file: None,
        }
    }

    /// A file-backed region (`mmap` of a file).
    pub fn new_file(start: VirtAddr, size: usize, protection: ProtectionFlags, file: FileBacking) -> Self {
        let mut r = Self::new(start, size, RegionType::MappedFile, protection);
        r.file = Some(file);
        r
    }

    /// The sub-range `[s, e)` of this region (same type / protection / backing,
    /// with the file offset advanced to match `s`).
    pub fn piece(&self, s: u64, e: u64) -> MemoryRegion {
        let mut r = self.clone();
        r.start = VirtAddr::new(s);
        r.size = (e - s) as usize;
        if let Some(f) = r.file.as_mut() {
            f.offset += s - self.start.as_u64();
        }
        r
    }
    
    /// Exclusive end address as a raw `u64`, saturating at `u64::MAX` so a region
    /// whose `start + size` would overflow (or leave the canonical range) never
    /// panics `VirtAddr::new` and never wraps below `start`.
    pub fn end_u64(&self) -> u64 {
        self.start.as_u64().saturating_add(self.size as u64)
    }

    /// End address (exclusive). Clamped to the canonical-low maximum; callers that
    /// need exact arithmetic should use [`end_u64`].
    pub fn end(&self) -> VirtAddr {
        // 0x0000_8000_0000_0000 is the first non-canonical low-half address; clamp
        // just below it so the value is always a valid canonical VirtAddr.
        const CANONICAL_LOW_MAX: u64 = 0x0000_7FFF_FFFF_F000;
        VirtAddr::new(self.end_u64().min(CANONICAL_LOW_MAX))
    }

    /// Check if address is within region (overflow-safe, raw `u64` compare).
    pub fn contains(&self, addr: VirtAddr) -> bool {
        let a = addr.as_u64();
        a >= self.start.as_u64() && a < self.end_u64()
    }

    /// Check if regions overlap (overflow-safe, raw `u64` compare).
    pub fn overlaps(&self, other: &MemoryRegion) -> bool {
        self.start.as_u64() < other.end_u64() && other.start.as_u64() < self.end_u64()
    }
}

// ============================================================
// Process Address Space
// ============================================================

/// Process address space layout
#[derive(Debug, Clone)]
pub struct AddressSpace {
    /// Process ID
    pub pid: ProcessId,
    /// Memory regions
    pub regions: Vec<MemoryRegion>,
    /// Heap start
    pub heap_start: VirtAddr,
    /// Current heap end (brk)
    pub heap_end: VirtAddr,
    /// Stack top (highest address)
    pub stack_top: VirtAddr,
    /// Stack bottom (lowest address, grows down)
    pub stack_bottom: VirtAddr,
    /// Next free VA for anonymous `mmap` (bump cursor; grows upward in a window
    /// well clear of the heap below and the stack above).
    pub mmap_next: VirtAddr,
}

impl AddressSpace {
    /// Create a new address space for a process
    pub fn new(pid: ProcessId) -> Self {
        // Standard virtual memory layout:
        // 0x0000_0000_0000_0000 - NULL guard (unmapped)
        // 0x0000_0000_0040_0000 - Code start
        // 0x0000_0000_1000_0000 - Heap start
        // ...
        // 0x0000_7FFF_FFFF_F000 - Stack top
        // 0x0000_8000_0000_0000+ - Kernel space (not accessible)
        
        let heap_start = VirtAddr::new(0x0000_0000_1000_0000);
        let stack_top = VirtAddr::new(0x0000_7FFF_FFFF_0000);
        
        AddressSpace {
            pid,
            regions: Vec::new(),
            heap_start,
            heap_end: heap_start,
            stack_top,
            stack_bottom: stack_top - 64u64 * 1024, // 64KB initial stack
            // mmap window: 0x5000_xxxx — between the heap (0x1000_0000) and the
            // SHM window (0x6800…) / stack (0x7FFF…), with room to grow.
            mmap_next: VirtAddr::new(0x0000_5000_0000_0000),
        }
    }
    
    /// Add a memory region
    pub fn add_region(&mut self, region: MemoryRegion) -> Result<(), &'static str> {
        // Check for overlaps
        for existing in &self.regions {
            if existing.overlaps(&region) {
                return Err("Region overlaps with existing region");
            }
        }
        
        self.regions.push(region);
        Ok(())
    }
    
    /// Remove `[lo, hi)` from every region of type `ty`, trimming or splitting
    /// regions that only partially overlap (munmap of part of a mapping).
    pub fn remove_range(&mut self, lo: u64, hi: u64, ty: RegionType) {
        let mut out = Vec::with_capacity(self.regions.len() + 1);
        for r in self.regions.drain(..) {
            let (s, e) = (r.start.as_u64(), r.end_u64());
            if r.region_type != ty || e <= lo || s >= hi {
                out.push(r);
                continue;
            }
            if s < lo {
                out.push(r.piece(s, lo));
            }
            if e > hi {
                out.push(r.piece(hi, e));
            }
        }
        self.regions = out;
    }

    /// munmap bookkeeping: remove `[lo, hi)` from every anonymous and file-backed
    /// mapping (the region kinds `mmap` creates).
    pub fn remove_mapped_range(&mut self, lo: u64, hi: u64) {
        self.remove_range(lo, hi, RegionType::Anonymous);
        self.remove_range(lo, hi, RegionType::MappedFile);
    }

    /// Total bytes of user virtual address space described by the region list
    /// (the RLIMIT_AS quantity).
    pub fn virtual_size(&self) -> u64 {
        self.regions
            .iter()
            .filter(|r| r.region_type != RegionType::Kernel)
            .map(|r| r.size as u64)
            .sum()
    }

    /// Set the protection of the parts of `[lo, hi)` covered by regions of type
    /// `ty` (mprotect), splitting at the boundaries.
    pub fn reprotect_range(&mut self, lo: u64, hi: u64, ty: RegionType, prot: ProtectionFlags) {
        let mut out = Vec::with_capacity(self.regions.len() + 2);
        for r in self.regions.drain(..) {
            let (s, e) = (r.start.as_u64(), r.end_u64());
            if r.region_type != ty || e <= lo || s >= hi {
                out.push(r);
                continue;
            }
            let (ms, me) = (s.max(lo), e.min(hi));
            if s < ms {
                out.push(r.piece(s, ms));
            }
            let mut mid = r.piece(ms, me);
            mid.protection = prot;
            out.push(mid);
            if me < e {
                out.push(r.piece(me, e));
            }
        }
        self.regions = out;
    }

    /// Find region containing address
    pub fn find_region(&self, addr: VirtAddr) -> Option<&MemoryRegion> {
        self.regions.iter().find(|r| r.contains(addr))
    }
    
    /// Check if access is permitted
    pub fn check_access(&self, addr: VirtAddr, write: bool, execute: bool) -> bool {
        if let Some(region) = self.find_region(addr) {
            if !region.protection.is_readable() {
                return false;
            }
            if write && !region.protection.is_writable() {
                return false;
            }
            if execute && !region.protection.is_executable() {
                return false;
            }
            true
        } else {
            false
        }
    }
    
    /// True if `[lo, hi)` overlaps any existing region of a type other than the one
    /// being grown — so heap/stack growth can't silently run over code, rodata,
    /// mmap, shared, or guard regions (the old checks only compared heap vs stack).
    fn collides_with_other_region(&self, lo: u64, hi: u64, growing: RegionType) -> bool {
        self.regions.iter().any(|r| {
            r.region_type != growing
                && lo < r.end_u64()
                && r.start.as_u64() < hi
        })
    }

    /// Grow heap (brk syscall)
    pub fn grow_heap(&mut self, new_end: VirtAddr) -> Result<VirtAddr, &'static str> {
        if new_end < self.heap_start {
            return Err("Cannot shrink heap below start");
        }
        if new_end >= self.stack_bottom {
            return Err("Heap would collide with stack");
        }
        // The newly-claimed span must not run over any other region (code, rodata,
        // mmap, shared memory, guard pages).
        if self.collides_with_other_region(
            self.heap_end.as_u64(),
            new_end.as_u64(),
            RegionType::Heap,
        ) {
            return Err("Heap would collide with an existing region");
        }

        self.heap_end = new_end;
        Ok(self.heap_end)
    }

    /// Maximum stack growth serviced by a single guard-page fault. A fault far below
    /// the current bottom is almost certainly a wild pointer, not real growth; we
    /// refuse to map an enormous gap in one step (which would also reserve huge VA).
    const MAX_STACK_GROWTH: u64 = 1 * 1024 * 1024; // 1 MiB

    /// Grow stack (called on stack guard page fault)
    pub fn grow_stack(&mut self, fault_addr: VirtAddr) -> Result<(), &'static str> {
        if fault_addr >= self.stack_bottom {
            return Err("Not a stack growth");
        }
        if fault_addr < self.heap_end {
            return Err("Stack would collide with heap");
        }

        let new_bottom = VirtAddr::new(fault_addr.as_u64() & !0xFFF);
        // Bound the jump: a fault more than MAX_STACK_GROWTH below the current bottom
        // is a wild access, not legitimate incremental stack growth.
        if self.stack_bottom.as_u64().saturating_sub(new_bottom.as_u64())
            > Self::MAX_STACK_GROWTH
        {
            return Err("Stack growth too large (likely wild pointer)");
        }
        // The new stack span must not run over any other region.
        if self.collides_with_other_region(
            new_bottom.as_u64(),
            self.stack_top.as_u64(),
            RegionType::Stack,
        ) {
            return Err("Stack would collide with an existing region");
        }

        self.stack_bottom = new_bottom;
        Ok(())
    }
}

// ============================================================
// Guard Pages
// ============================================================

/// Guard page manager — prevents buffer overflows by reserving pages that must
/// never be mapped. Guards are tracked PER ADDRESS SPACE (a process's stack guard
/// is meaningless in another's), plus a small set of global guards (e.g. the NULL
/// page) that apply to every process. Enforcement is real: [`enforce_guard_page`]
/// actively clears the page's PTE so any access faults, and the page-fault handler
/// consults [`is_guard_page`] to classify the fault as an overflow.
pub struct GuardPageManager {
    /// Per-process guard pages (page-aligned VAs).
    per_pid: BTreeMap<ProcessId, Vec<VirtAddr>>,
    /// Global guard pages applying to every address space (e.g. NULL).
    global: Vec<VirtAddr>,
}

impl GuardPageManager {
    pub const fn new() -> Self {
        GuardPageManager {
            per_pid: BTreeMap::new(),
            global: Vec::new(),
        }
    }

    /// Record a per-process guard page. Does NOT touch page tables — callers use the
    /// free function [`enforce_guard_page`] which also clears the PTE.
    pub fn add_guard_page(&mut self, pid: ProcessId, addr: VirtAddr) {
        let aligned = VirtAddr::new(addr.as_u64() & !0xFFF);
        let list = self.per_pid.entry(pid).or_insert_with(Vec::new);
        if !list.contains(&aligned) {
            list.push(aligned);
        }
    }

    /// Record a global guard page (applies to every process).
    pub fn add_global_guard(&mut self, addr: VirtAddr) {
        let aligned = VirtAddr::new(addr.as_u64() & !0xFFF);
        if !self.global.contains(&aligned) {
            self.global.push(aligned);
        }
    }

    /// Drop all guard records for an exited process.
    pub fn forget_process(&mut self, pid: ProcessId) {
        self.per_pid.remove(&pid);
    }

    /// Check if an address is a guard page for `pid` (or a global guard).
    pub fn is_guard_page(&self, pid: ProcessId, addr: VirtAddr) -> bool {
        let aligned = VirtAddr::new(addr.as_u64() & !0xFFF);
        if self.global.contains(&aligned) {
            return true;
        }
        self.per_pid
            .get(&pid)
            .map(|l| l.contains(&aligned))
            .unwrap_or(false)
    }

    /// Classify a fault address.
    pub fn handle_fault(&self, pid: ProcessId, addr: VirtAddr) -> GuardFaultAction {
        if self.is_guard_page(pid, addr) {
            GuardFaultAction::StackOverflow
        } else {
            GuardFaultAction::NotGuardPage
        }
    }
}

/// Install a guard page for a process: clear its PTE so the page is non-present
/// (every access faults) and record it. The PTE clear runs with the guard lock
/// released to avoid a lock-order inversion with the frame allocator. Returns the
/// page-table operation result.
pub fn enforce_guard_page(
    pml4_phys: x86_64::PhysAddr,
    pid: ProcessId,
    addr: VirtAddr,
) -> Result<(), crate::kernel::memory::MapError> {
    let aligned = addr.as_u64() & !0xFFF;
    // Make the page genuinely non-present (best-effort: an already-unmapped page is
    // fine — the unmap walker tolerates missing leaves).
    crate::kernel::memory::unmap_user_range(pml4_phys, aligned, 1)?;
    GUARD_PAGES.lock().add_guard_page(pid, VirtAddr::new(aligned));
    Ok(())
}

/// True if `addr` is a guard page for `pid` (handler-facing helper).
pub fn is_guard_fault(pid: ProcessId, addr: VirtAddr) -> bool {
    GUARD_PAGES.lock().is_guard_page(pid, addr)
}

/// What to do when a guard page is accessed
pub enum GuardFaultAction {
    /// Not a guard page fault
    NotGuardPage,
    /// Stack overflow detected
    StackOverflow,
    /// Heap overflow detected
    HeapOverflow,
    /// Buffer overflow in data section
    BufferOverflow,
}

// ============================================================
// Stack Canary
// ============================================================

/// Stack canary value for detecting buffer overflows.
///
/// Seeded at boot from the hardware entropy source (RDSEED/RDRAND, TSC fallback),
/// NOT a fixed compile-time constant: a predictable canary is forgeable, so an
/// attacker who can write a controlled overflow could restore the known value and
/// defeat the check. `0` is reserved as "not yet initialized".
static STACK_CANARY: core::sync::atomic::AtomicU64 = core::sync::atomic::AtomicU64::new(0);

/// Initialize the stack canary with run-time entropy. Idempotent; call once at boot
/// after the entropy source is available.
pub fn init_canary() {
    // Force a non-zero value (0 is our "uninitialized" sentinel).
    let mut v = crate::kernel::aslr::entropy64();
    if v == 0 {
        v = 0x9E37_79B9_7F4A_7C15;
    }
    STACK_CANARY.store(v, core::sync::atomic::Ordering::SeqCst);
}

/// Current canary value (for installing into fresh stack frames).
#[inline(always)]
pub fn canary_value() -> u64 {
    STACK_CANARY.load(core::sync::atomic::Ordering::Relaxed)
}

/// Validate stack canary.
#[inline(always)]
pub fn check_canary(canary: u64) -> bool {
    canary == STACK_CANARY.load(core::sync::atomic::Ordering::Relaxed)
}

// ============================================================
// Memory Sanitization
// ============================================================

// These three helpers dereference caller-supplied raw pointers, so they CANNOT be
// safe `fn`: a safe function must be sound for every possible argument, and these
// would happily read/write through a dangling, misaligned, or wild pointer. They
// are `unsafe fn` with explicit validity requirements; callers that have a slice
// should prefer the `*_slice` wrappers below, which carry the bound in the type.

/// Securely clear memory (prevent the compiler from optimizing the write away).
///
/// # Safety
/// `ptr` must be valid for writes of `len` bytes and properly aligned for `u8`
/// (any alignment), and the whole `[ptr, ptr+len)` range must stay within a single
/// live allocation for the duration of the call.
#[inline(never)]
pub unsafe fn secure_zero(ptr: *mut u8, len: usize) {
    core::ptr::write_bytes(ptr, 0, len);
    // Memory barrier to ensure writes complete
    core::sync::atomic::compiler_fence(core::sync::atomic::Ordering::SeqCst);
}

/// Securely clear a slice — the safe, bounds-carrying entry point.
#[inline(never)]
pub fn secure_zero_slice(buf: &mut [u8]) {
    // SAFETY: a `&mut [u8]` guarantees a valid, writable, correctly-sized region.
    unsafe { secure_zero(buf.as_mut_ptr(), buf.len()) }
}

/// Fill memory with a poison pattern (for debugging use-after-free).
///
/// # Safety
/// Same requirements as [`secure_zero`]: `ptr` valid for writes of `len` bytes
/// within a single live allocation.
pub unsafe fn poison_memory(ptr: *mut u8, len: usize) {
    core::ptr::write_bytes(ptr, 0xAA, len);
}

/// Poison a slice — the safe, bounds-carrying entry point.
pub fn poison_slice(buf: &mut [u8]) {
    // SAFETY: a `&mut [u8]` guarantees a valid, writable, correctly-sized region.
    unsafe { poison_memory(buf.as_mut_ptr(), buf.len()) }
}

/// Check if memory is poisoned.
///
/// # Safety
/// `ptr` must be valid for reads of `len` bytes within a single live allocation.
pub unsafe fn is_poisoned(ptr: *const u8, len: usize) -> bool {
    for i in 0..len {
        if *ptr.add(i) != 0xAA {
            return false;
        }
    }
    true
}

/// Check whether a slice is poisoned — the safe, bounds-carrying entry point.
pub fn is_poisoned_slice(buf: &[u8]) -> bool {
    // SAFETY: a `&[u8]` guarantees a valid, readable, correctly-sized region.
    unsafe { is_poisoned(buf.as_ptr(), buf.len()) }
}

// ============================================================
// Global State
// ============================================================

lazy_static! {
    /// Guard page manager
    pub static ref GUARD_PAGES: Mutex<GuardPageManager> = Mutex::new(GuardPageManager::new());
    
    /// Process address spaces
    pub static ref ADDRESS_SPACES: Mutex<BTreeMap<ProcessId, AddressSpace>> = 
        Mutex::new(BTreeMap::new());
}

/// Create address space for a new process
pub fn create_address_space(pid: ProcessId) {
    let mut spaces = ADDRESS_SPACES.lock();
    spaces.insert(pid, AddressSpace::new(pid));
}

/// R5 — clone the parent's VMA metadata into the child (for `fork`). The child's
/// virtual layout is identical to the parent's: the same regions and heap/stack/
/// mmap cursors, so the VMA-authoritative fault fallback and brk/stack checks behave
/// the same in both. The actual page frames are duplicated separately by
/// `memory::fork_copy_address_space`; this is only the protection bookkeeping.
pub fn clone_address_space(parent: ProcessId, child: ProcessId) {
    let mut spaces = ADDRESS_SPACES.lock();
    let snapshot = spaces.get(&parent).map(|p| {
        (
            p.regions.clone(),
            p.heap_start,
            p.heap_end,
            p.stack_top,
            p.stack_bottom,
            p.mmap_next,
        )
    });
    if let Some((regions, heap_start, heap_end, stack_top, stack_bottom, mmap_next)) = snapshot {
        let dst = spaces.entry(child).or_insert_with(|| AddressSpace::new(child));
        dst.regions = regions;
        dst.heap_start = heap_start;
        dst.heap_end = heap_end;
        dst.stack_top = stack_top;
        dst.stack_bottom = stack_bottom;
        dst.mmap_next = mmap_next;
    }
}

/// Remove address space when process exits
pub fn destroy_address_space(pid: ProcessId) {
    // MAP_SHARED file mappings: harvest the pages this process dirtied into the
    // page cache and queue the files for write-back (done by the next memory
    // syscall — no disk I/O on the exit path). Bounded locking: exit can run at
    // a preemption point.
    let shared_maps: Vec<(alloc::string::String, u64, u64, usize)> = match ADDRESS_SPACES.try_lock() {
        Some(spaces) => spaces
            .get(&pid)
            .map(|s| {
                s.regions
                    .iter()
                    .filter_map(|r| {
                        r.file
                            .as_ref()
                            .filter(|f| f.shared)
                            .map(|f| (f.key.clone(), f.offset, r.start.as_u64(), r.size / 4096))
                    })
                    .collect()
            })
            .unwrap_or_default(),
        None => Vec::new(),
    };
    if !shared_maps.is_empty() {
        let pml4 = crate::kernel::process::PROCESS_MANAGER
            .try_lock()
            .and_then(|pm| pm.page_table_phys_of(pid));
        if let Some(pml4) = pml4 {
            for (key, off, start, pages) in shared_maps {
                let dirty = crate::kernel::memory::harvest_dirty_shared(
                    x86_64::PhysAddr::new(pml4),
                    start,
                    pages,
                    false,
                );
                if !dirty.is_empty() {
                    let idxs: Vec<u64> = dirty.iter().map(|p| off / 4096 + p).collect();
                    crate::kernel::memory::pagecache::mark_dirty(&key, &idxs, false);
                    crate::kernel::memory::pagecache::add_pending(&key, false);
                }
            }
        }
    }

    // Reclaim the dying process's user-space frames (page tables + private leaf
    // frames). Safety gates:
    //   1. Switch to the kernel address space first, so THIS CPU is NOT running on
    //      the page tables we're about to free (the scheduler switches to the next
    //      process afterwards). `free_user_address_space` independently re-checks
    //      CR3 and refuses to free the live address space, so this is enforced even
    //      if a future caller forgets to switch.
    //   2. Never free the kernel PML4 (a process whose page table somehow aliases
    //      it, or pid 0/uninitialized) — that would unmap the kernel.
    //   3. SMP: switch to the kernel AS ONLY IF the dying AS is the one live on THIS
    //      CPU's CR3. A CPU tearing down a process it ISN'T running (cross-CPU kill,
    //      R1-M4c) must NOT switch — that would yank it off its OWN current process's
    //      address space and fault on iretq. The owning CPU drops the dying AS's TLB
    //      entries via its own CR3 reload when it deschedules.
    if let Some(phys) = crate::kernel::process::PROCESS_MANAGER.lock().page_table_phys_of(pid) {
        let is_kernel = crate::kernel::memory::kernel_page_table_phys()
            .map(|k| k.as_u64() == phys)
            .unwrap_or(false);
        if !is_kernel {
            let active = x86_64::registers::control::Cr3::read().0.start_address().as_u64();
            if active == phys {
                crate::kernel::memory::switch_to_kernel_address_space();
            }
            // R5-P2: tear down through the owning handle (consumes it). Delegates to
            // free_user_address_space; refcount-aware (shared/COW frames freed only at
            // their last owner). Fully-qualified to disambiguate from this module's own
            // (VMA-list) `AddressSpace`.
            let freed =
                crate::kernel::memory::AddressSpace::from_phys(x86_64::PhysAddr::new(phys)).destroy();
            crate::serial_println!("[mem] reclaimed {} frames for pid={}", freed, pid);
        }
    }

    let mut spaces = ADDRESS_SPACES.lock();
    spaces.remove(&pid);
    drop(spaces);

    // Drop this process's guard-page records so the table doesn't grow unbounded.
    GUARD_PAGES.lock().forget_process(pid);
}

/// Get address space for a process
pub fn get_address_space(pid: ProcessId) -> Option<AddressSpace> {
    let spaces = ADDRESS_SPACES.lock();
    spaces.get(&pid).cloned()
}

// ============================================================
// Initialization
// ============================================================

/// Initialize memory protection
pub fn init() {
    // Seed the stack canary from hardware entropy (must run before any canary use).
    init_canary();

    // Register the NULL page as a global guard (defense in depth; the page is also
    // never mapped, so a null deref faults regardless).
    GUARD_PAGES.lock().add_global_guard(VirtAddr::new(0));

    crate::serial_println!("[memprot] Memory protection initialized (canary seeded)");
}
