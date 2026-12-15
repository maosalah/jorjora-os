//! مخصص الكومة - Heap Allocator
//! 
//! مخصص ذاكرة للكومة باستخدام قائمة الكتل الحرة

use alloc::alloc::{GlobalAlloc, Layout};
use alloc::vec::Vec;
use core::ptr::null_mut;
use lazy_static::lazy_static;
use spin::Mutex;
use x86_64::{
    structures::paging::{
        mapper::MapToError, FrameAllocator, Mapper, Page, PageTableFlags, Size4KiB,
    },
    VirtAddr,
};

/// عنوان بداية الكومة
pub const HEAP_START: usize = 0x_4444_4444_0000;
/// حجم الكومة (96 ميجابايت). The ELF loader stages each user image's full
/// memsz (BSS included) in this heap before mapping it, so it must comfortably
/// exceed the sum of the resident user images. The full-screen login greeter
/// renders at 2× supersampling into a multi-MiB offscreen buffer while the
/// compositor (~13 MiB) is still resident, so the shared heap needs the extra
/// headroom (physical RAM is 512 MiB — see build.sh `-m`).
pub const HEAP_SIZE: usize = 96 * 1024 * 1024;

const OOM_RESERVE_SIZE: usize = 128 * 1024;

lazy_static! {
    static ref OOM_EMERGENCY_RESERVE: Mutex<Option<Vec<u8>>> = Mutex::new(None);
}

pub fn init_oom_reserve() {
    let mut reserve = Vec::with_capacity(OOM_RESERVE_SIZE);
    reserve.resize(OOM_RESERVE_SIZE, 0);
    *OOM_EMERGENCY_RESERVE.lock() = Some(reserve);
}

pub fn release_oom_reserve() -> bool {
    OOM_EMERGENCY_RESERVE.lock().take().is_some()
}

/// تهيئة الكومة
pub fn init_heap(
    mapper: &mut impl Mapper<Size4KiB>,
    frame_allocator: &mut impl FrameAllocator<Size4KiB>,
) -> Result<(), MapToError<Size4KiB>> {
    let page_range = {
        let heap_start = VirtAddr::new(HEAP_START as u64);
        let heap_end = heap_start + HEAP_SIZE - 1u64;
        let heap_start_page = Page::containing_address(heap_start);
        let heap_end_page = Page::containing_address(heap_end);
        Page::range_inclusive(heap_start_page, heap_end_page)
    };

    for page in page_range {
        let frame = frame_allocator
            .allocate_frame()
            .ok_or(MapToError::FrameAllocationFailed)?;
        // W^X: the kernel heap holds data only, never code — map it NO_EXECUTE so a
        // heap-corruption write can't be turned into executable code.
        let flags = PageTableFlags::PRESENT | PageTableFlags::WRITABLE | PageTableFlags::NO_EXECUTE;
        unsafe {
            mapper.map_to(page, frame, flags, frame_allocator)?.flush()
        };
    }

    unsafe {
        ALLOCATOR.lock().init(HEAP_START, HEAP_SIZE);
    }

    Ok(())
}

/// Wrapper to satisfy orphan rules for GlobalAlloc impl
pub struct Locked<A> {
    inner: spin::Mutex<A>,
}

impl<A> Locked<A> {
    pub const fn new(inner: A) -> Self {
        Locked { inner: spin::Mutex::new(inner) }
    }
    pub fn lock(&self) -> spin::MutexGuard<'_, A> {
        self.inner.lock()
    }
}

struct ListNode {
    size: usize,
    next: Option<&'static mut ListNode>,
}

impl ListNode {
    const fn new(size: usize) -> Self {
        ListNode { size, next: None }
    }
    fn start_addr(&self) -> usize {
        self as *const Self as usize
    }
    fn end_addr(&self) -> usize {
        self.start_addr() + self.size
    }
}

pub struct LinkedListAllocator {
    head: ListNode,
}

impl LinkedListAllocator {
    pub const fn new() -> Self {
        Self { head: ListNode::new(0) }
    }

    pub unsafe fn init(&mut self, heap_start: usize, heap_size: usize) {
        self.add_free_region(heap_start, heap_size);
    }

    /// Insert a free region into the list, keeping it sorted by address and
    /// coalescing with adjacent regions to avoid fragmentation-driven OOM.
    unsafe fn add_free_region(&mut self, addr: usize, size: usize) {
        // Reject (gracefully — never panic) any free that can't form a valid node
        // or would corrupt the list. Dropping a bad free leaks at worst; splicing
        // it would clobber a live node or hand the same RAM out twice. This makes
        // the allocator robust to an over-aligned leading fragment smaller than a
        // ListNode, a misaligned/out-of-heap pointer, an overflowing range, and a
        // double/overlapping free.
        if size < core::mem::size_of::<ListNode>() {
            return;
        }
        if align_up(addr, core::mem::align_of::<ListNode>()) != addr {
            return;
        }
        let end = match addr.checked_add(size) {
            Some(e) => e,
            None => return,
        };
        if addr < HEAP_START || end > HEAP_START + HEAP_SIZE {
            return;
        }

        // Walk to the node after which the new region belongs (address order).
        let mut current = &mut self.head;
        while let Some(ref next) = current.next {
            if next.start_addr() > addr {
                break;
            }
            current = current.next.as_mut().unwrap();
        }

        // Overlap / double-free guard: the freed range must sit strictly between
        // the previous free region's end and the next free region's start. A hit
        // means the same memory is being freed twice (or overlaps a live node).
        if current.size > 0 && addr < current.end_addr() {
            return;
        }
        if let Some(ref next) = current.next {
            if end > next.start_addr() {
                return;
            }
        }

        // If the previous (real) region ends exactly where this one starts,
        // grow it in place instead of inserting a new node.
        if current.size > 0 && current.end_addr() == addr {
            current.size += size;
            Self::coalesce_forward(current);
            return;
        }

        // Otherwise splice in a fresh node and merge with the successor.
        let node_ptr = addr as *mut ListNode;
        let mut node = ListNode::new(size);
        node.next = current.next.take();
        node_ptr.write(node);
        current.next = Some(&mut *node_ptr);
        Self::coalesce_forward(current.next.as_mut().unwrap());
    }

    /// Merge `region` with its immediate successors while they are contiguous.
    fn coalesce_forward(region: &mut ListNode) {
        loop {
            let adjacent = match region.next {
                Some(ref next) => region.end_addr() == next.start_addr(),
                None => false,
            };
            if !adjacent {
                break;
            }
            let next = region.next.take().unwrap();
            region.size += next.size;
            region.next = next.next.take();
        }
    }

    fn find_region(&mut self, size: usize, align: usize) -> Option<(&'static mut ListNode, usize)> {
        let mut current = &mut self.head;
        while let Some(ref mut region) = current.next {
            if let Ok(alloc_start) = Self::alloc_from_region(region, size, align) {
                let next = region.next.take();
                let ret = Some((current.next.take().unwrap(), alloc_start));
                current.next = next;
                return ret;
            } else {
                current = current.next.as_mut().unwrap();
            }
        }
        None
    }

    fn alloc_from_region(region: &ListNode, size: usize, align: usize) -> Result<usize, ()> {
        let alloc_start = align_up(region.start_addr(), align);
        let alloc_end = alloc_start.checked_add(size).ok_or(())?;
        if alloc_end > region.end_addr() { return Err(()); }
        let excess_size = region.end_addr() - alloc_end;
        if excess_size > 0 && excess_size < core::mem::size_of::<ListNode>() { return Err(()); }
        Ok(alloc_start)
    }

    fn size_align(layout: Layout) -> (usize, usize) {
        let layout = layout
            .align_to(core::mem::align_of::<ListNode>())
            .expect("alignment error")
            .pad_to_align();
        let size = layout.size().max(core::mem::size_of::<ListNode>());
        (size, layout.align())
    }
}

unsafe impl GlobalAlloc for Locked<LinkedListAllocator> {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        // Hold the allocator lock with interrupts disabled: otherwise an interrupt
        // handler that allocates while this CPU holds the lock would spin forever
        // (the spin Mutex isn't re-entrant). Cheap — the critical section is short.
        x86_64::instructions::interrupts::without_interrupts(|| self.alloc_locked(layout))
    }

    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        let (size, _) = LinkedListAllocator::size_align(layout);
        x86_64::instructions::interrupts::without_interrupts(|| {
            self.lock().add_free_region(ptr as usize, size)
        });
    }
}

impl Locked<LinkedListAllocator> {
    /// The real allocation body, run with interrupts already disabled.
    unsafe fn alloc_locked(&self, layout: Layout) -> *mut u8 {
        let (size, align) = LinkedListAllocator::size_align(layout);
        let mut allocator = self.lock();
        if let Some((region, alloc_start)) = allocator.find_region(size, align) {
            // Snapshot the region bounds before returning any sub-range: freeing the
            // leading gap rewrites the header stored at `region_start`, so a later
            // `region.end_addr()` would read a clobbered size.
            let region_start = region.start_addr();
            let region_end = region.end_addr();
            let alloc_end = alloc_start.checked_add(size).expect("overflow");
            // Return the leading alignment gap `[region_start, alloc_start)` (present
            // when align > the region's natural alignment) instead of leaking it on
            // every over-aligned allocation.
            let front = alloc_start - region_start;
            if front > 0 {
                allocator.add_free_region(region_start, front);
            }
            let excess_size = region_end - alloc_end;
            if excess_size > 0 {
                allocator.add_free_region(alloc_end, excess_size);
            }
            alloc_start as *mut u8
        } else {
            null_mut()
        }
    }
}

fn align_up(addr: usize, align: usize) -> usize {
    (addr + align - 1) & !(align - 1)
}

#[global_allocator]
static ALLOCATOR: Locked<LinkedListAllocator> = Locked::new(LinkedListAllocator::new());

#[cfg(feature = "test_mode")]
mod tests {
    use alloc::boxed::Box;
    use alloc::vec::Vec;

    /// Regression test for the fragmentation-driven OOM: repeatedly allocating
    /// and freeing many small, differently-sized blocks must NOT exhaust the
    /// heap, because freed regions are coalesced.  Before the coalescing fix a
    /// loop like this fragmented the free list until a small alloc failed.
    pub fn alloc_free_churn_does_not_leak() {
        for _ in 0..10_000 {
            let a = Box::new([0u8; 24]);
            let b = Box::new([1u8; 48]);
            let c = Box::new([2u8; 72]);
            assert_eq!(a[0], 0);
            assert_eq!(b[0], 1);
            assert_eq!(c[0], 2);
            // dropped here -> freed and must be reusable next iteration
        }

        // After heavy churn a large contiguous allocation must still succeed,
        // proving the free list re-coalesced rather than fragmenting.
        let big: Vec<u8> = Vec::with_capacity(64 * 1024);
        assert!(big.capacity() >= 64 * 1024);
    }

    /// Growing a `Vec` (realloc path) must preserve contents across many
    /// reallocations.
    pub fn vec_growth_preserves_data() {
        let mut v = Vec::new();
        for i in 0..5_000usize {
            v.push((i & 0xff) as u8);
        }
        for i in 0..5_000usize {
            assert_eq!(v[i], (i & 0xff) as u8);
        }
    }
}

/// Test registry consumed by `kernel::testing::run_all` under `test_mode`.
#[cfg(feature = "test_mode")]
pub static TESTS: &[crate::kernel::testing::TestCase] = &[
    ("alloc_free_churn_does_not_leak", tests::alloc_free_churn_does_not_leak),
    ("vec_growth_preserves_data", tests::vec_growth_preserves_data),
];


