//! Minimal Ring-3 runtime for MikroOS GUI programs (mirrors the userland rt).
//! Entry point, panic handler, and a bump heap in `.bss`.

use core::alloc::{GlobalAlloc, Layout};
use core::cell::UnsafeCell;
use core::fmt::{self, Write};
use core::ops::{Deref, DerefMut};
use core::panic::PanicInfo;
use core::ptr::null_mut;
use core::sync::atomic::{AtomicBool, Ordering};

use mikro_gui::sys;

struct StdoutWriter;
impl Write for StdoutWriter {
    fn write_str(&mut self, s: &str) -> fmt::Result {
        sys::write(sys::STDOUT, s.as_bytes());
        Ok(())
    }
}

// Stack protector (`-Z stack-protector=strong`, inherited from the repo-root
// .cargo/config.toml): the very first thing `_start` does — before any Rust
// function that returns is on the stack — is fill `__stack_chk_guard` from
// the kernel CSPRNG via getrandom (SYS_GETRANDOM = 235), then zero its low
// byte (string overflows stop at NUL). If the syscall is refused the
// compile-time fallback value below stays in place.
#[cfg(target_arch = "x86_64")]
core::arch::global_asm!(
    ".section .text._start",
    ".global _start",
    "_start:",
    "    lea rdi, [rip + __stack_chk_guard]",
    "    mov esi, 8",
    "    xor edx, edx",
    "    mov eax, 235",
    "    int 0x80",
    "    mov byte ptr [rip + __stack_chk_guard], 0",
    "    mov rdi, [rsp]",      // argc
    "    lea rsi, [rsp + 8]",  // argv
    "    call rust_main",
    "    mov rdi, rax",        // exit status = return value
    "    xor eax, eax",        // SYS_EXIT = 0
    "    int 0x80",
    "1:  jmp 1b",
);

// aarch64 mirror of the x86 entry above. The kernel enters `_start` with sp
// 16-byte aligned and pointing at argc (argv[], NULL, envp[], NULL follow, the
// same SysV layout as x86); no argument registers are set. getrandom(ptr, 8, 0)
// = svc #0 with x8 = 235, args in x0..x2. x29/x30 are zeroed so frame-pointer
// walks stop at `_start`. rust_main returns an i32 in w0; sign-extend it for
// exit (SYS_EXIT = 0).
#[cfg(target_arch = "aarch64")]
core::arch::global_asm!(
    ".section .text._start, \"ax\"",
    ".global _start",
    "_start:",
    "    adrp x0, __stack_chk_guard",
    "    add  x0, x0, :lo12:__stack_chk_guard",
    "    mov  x1, #8",
    "    mov  x2, #0",
    "    mov  x8, #235",
    "    svc  #0",
    "    adrp x9, __stack_chk_guard",
    "    strb wzr, [x9, :lo12:__stack_chk_guard]",
    "    mov  x29, #0",
    "    mov  x30, #0",
    "    ldr  x0, [sp]",       // argc
    "    add  x1, sp, #8",     // argv
    "    bl   rust_main",
    "    sxtw x0, w0",         // exit status = return value
    "    mov  x8, #0",         // SYS_EXIT = 0
    "    svc  #0",
    "1:  b    1b",
);

/// Stack-protector guard (see `_start`). Fallback value until seeded.
#[no_mangle]
pub static mut __stack_chk_guard: u64 = 0x5A17_C0DE_9E3D_7100;

/// Called by compiler-inserted epilogue checks on a smashed canary: report
/// and exit immediately (status 134, like SIGABRT) without unwinding through
/// the corrupted frame.
#[no_mangle]
pub extern "C" fn __stack_chk_fail() -> ! {
    sys::write(sys::STDERR, b"\r\n[gui] *** stack smashing detected ***: terminated\r\n");
    sys::exit(134)
}

#[panic_handler]
fn panic(info: &PanicInfo) -> ! {
    let mut w = StdoutWriter;
    let _ = w.write_str("\r\n[gui] ");
    let _ = write!(w, "{}", info);
    let _ = w.write_str("\r\n");
    sys::exit(101)
}

// 10 MiB. Base live set is ~4.3 MiB (3 MiB backbuffer + ~0.8 MiB partial-present
// scratch + glyph cache; the embedded font is borrowed, not copied). On top of
// that the compositor keeps a per-window offscreen `Surface` (≈0.5–0.9 MiB each)
// + a cached shadow texture, plus transient VT-screen buffers. Because the
// allocator below *frees* (coalescing free list), this is a working-set ceiling,
// not a cumulative one: closing a window, shrinking a surface, or finishing an
// animation returns the memory, so opening/closing windows no longer leaks.
//
// The whole heap is a BSS region the kernel ELF loader must stage as ONE
// contiguous allocation from its 32 MiB heap (shared with the in-memory VFS +
// every other process). So each GUI binary sizes its OWN heap via a crate-level
// `GUI_HEAP_SIZE` const — the heavy compositor takes ~13 MiB, but lightweight
// client apps (terminal, …) take far less so several can run at once without
// exhausting the kernel heap. A brk/mmap-backed growable heap would remove this.
const HEAP_SIZE: usize = crate::GUI_HEAP_SIZE;

#[repr(align(16))]
struct Heap(UnsafeCell<[u8; HEAP_SIZE]>);
unsafe impl Sync for Heap {}
static HEAP: Heap = Heap(UnsafeCell::new([0; HEAP_SIZE]));

// ── A real (free-capable) heap allocator ────────────────────────────────────
//
// A coalescing free-list allocator (ported from the kernel's `LinkedListAllocator`)
// so the GUI can `dealloc`: window surfaces, shadow textures and VT buffers all
// return their memory when dropped, instead of being stranded forever as they
// were under the previous bump allocator. The free list is kept sorted by address
// and adjacent regions are merged on free, so churn (open/close/resize) doesn't
// fragment the heap into an early OOM.

/// A `core`-only spinlock making the allocator `Sync`. The compositor is single
/// threaded so this never actually contends; it exists to satisfy `GlobalAlloc`.
struct Locked<A> {
    locked: AtomicBool,
    inner: UnsafeCell<A>,
}
unsafe impl<A> Sync for Locked<A> {}

impl<A> Locked<A> {
    const fn new(inner: A) -> Self {
        Locked { locked: AtomicBool::new(false), inner: UnsafeCell::new(inner) }
    }
    fn lock(&self) -> LockGuard<'_, A> {
        while self
            .locked
            .compare_exchange(false, true, Ordering::Acquire, Ordering::Relaxed)
            .is_err()
        {
            core::hint::spin_loop();
        }
        LockGuard { lock: self }
    }
}

struct LockGuard<'a, A> {
    lock: &'a Locked<A>,
}
impl<A> Deref for LockGuard<'_, A> {
    type Target = A;
    fn deref(&self) -> &A {
        unsafe { &*self.lock.inner.get() }
    }
}
impl<A> DerefMut for LockGuard<'_, A> {
    fn deref_mut(&mut self) -> &mut A {
        unsafe { &mut *self.lock.inner.get() }
    }
}
impl<A> Drop for LockGuard<'_, A> {
    fn drop(&mut self) {
        self.lock.locked.store(false, Ordering::Release);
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

struct LinkedListAllocator {
    head: ListNode,
    initialized: bool,
}

impl LinkedListAllocator {
    const fn new() -> Self {
        LinkedListAllocator { head: ListNode::new(0), initialized: false }
    }

    /// One-time setup: hand the whole static BSS heap to the free list. Done
    /// lazily on the first allocation (the GUI `_start` calls `rust_main`
    /// directly, with no boot-time heap-init hook).
    unsafe fn ensure_init(&mut self) {
        if !self.initialized {
            self.initialized = true;
            self.add_free_region(HEAP.0.get() as usize, HEAP_SIZE);
        }
    }

    unsafe fn add_free_region(&mut self, addr: usize, size: usize) {
        // Reject frees that are out of the heap, degenerate, or overlap an existing
        // free region. An invalid or DOUBLE free would otherwise splice an
        // overlapping node into the list — then a later `alloc` hands out memory
        // that overlaps a live allocation, and one write clobbers the other's
        // header (a null-pointer `Vec`), which crashed the compositor in blend_px /
        // resolve_downsample. Silently dropping the bad free is the safe choice:
        // it can leak at worst, never corrupt. (Heap integrity > reclaiming a byte.)
        let heap_base = HEAP.0.get() as *const u8 as usize;
        let heap_end = heap_base + HEAP_SIZE;
        let end = match addr.checked_add(size) {
            Some(e) => e,
            None => return,
        };
        if size < core::mem::size_of::<ListNode>() || addr < heap_base || end > heap_end {
            return;
        }
        // Keep the list address-sorted and coalesce adjacent regions.
        let mut current = &mut self.head;
        while let Some(ref next) = current.next {
            if next.start_addr() > addr {
                break;
            }
            current = current.next.as_mut().unwrap();
        }
        // Overlap (double-free) guard: the freed range must sit strictly between
        // the previous free region's end and the next free region's start. A hit
        // here means something tried to free memory that overlaps an already-free
        // block — a double-free / heap-corruption signal. Dropping it is the safe
        // choice; the WARN tells us the userspace heap is the corruption site.
        if current.size > 0 && addr < current.end_addr() {
            Self::warn_bad_free();
            return;
        }
        if let Some(ref next) = current.next {
            if end > next.start_addr() {
                Self::warn_bad_free();
                return;
            }
        }
        if current.size > 0 && current.end_addr() == addr {
            current.size += size;
            Self::coalesce_forward(current);
            return;
        }
        let node_ptr = addr as *mut ListNode;
        let mut node = ListNode::new(size);
        node.next = current.next.take();
        node_ptr.write(node);
        current.next = Some(&mut *node_ptr);
        Self::coalesce_forward(current.next.as_mut().unwrap());
    }

    /// Rate-limited warning that the overlap guard dropped a free — a double-free or
    /// heap-overlap was attempted, i.e. this process's heap is being corrupted.
    /// Static message ONLY: no allocation/format, because this runs while the
    /// allocator lock is held — re-entering the allocator here would deadlock.
    fn warn_bad_free() {
        use core::sync::atomic::AtomicUsize;
        static BAD_FREES: AtomicUsize = AtomicUsize::new(0);
        let n = BAD_FREES.fetch_add(1, Ordering::Relaxed) + 1;
        if n <= 4 || n % 256 == 0 {
            sys::debug(b"[heap] WARN: overlap guard dropped a double/overlapping free (userspace heap corruption)");
        }
    }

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
        if alloc_end > region.end_addr() {
            return Err(());
        }
        let excess = region.end_addr() - alloc_end;
        if excess > 0 && excess < core::mem::size_of::<ListNode>() {
            return Err(());
        }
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

// Live-bytes accounting for diagnosing leaks/fragmentation. `HEAP_USED` is the
// current allocated total; `HEAP_PEAK` the high-water mark. `heap_used()` lets a
// process (e.g. the compositor) log its memory so a steady climb (leak) is
// distinguishable from a one-off spike (fragmentation / working-set ceiling).
static HEAP_USED: core::sync::atomic::AtomicUsize = core::sync::atomic::AtomicUsize::new(0);
static HEAP_PEAK: core::sync::atomic::AtomicUsize = core::sync::atomic::AtomicUsize::new(0);

#[allow(dead_code)] // only some binaries report their heap
/// Current live allocated bytes (size-classed, so ≥ the requested totals).
pub fn heap_used() -> usize {
    HEAP_USED.load(Ordering::Relaxed)
}
#[allow(dead_code)]
/// High-water mark of live allocated bytes.
pub fn heap_peak() -> usize {
    HEAP_PEAK.load(Ordering::Relaxed)
}

unsafe impl GlobalAlloc for Locked<LinkedListAllocator> {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        let (size, align) = LinkedListAllocator::size_align(layout);
        let mut a = self.lock();
        a.ensure_init();
        if let Some((region, alloc_start)) = a.find_region(size, align) {
            // Snapshot the region's bounds BEFORE returning any sub-range: freeing
            // the leading gap rewrites the ListNode header that lives at
            // `region_start`, so reading `region.end_addr()` afterwards would see a
            // clobbered size. Capture both ends up front and never touch `region`
            // again.
            let region_start = region.start_addr();
            let region_end = region.end_addr();
            let alloc_end = alloc_start.checked_add(size).expect("overflow");
            // Return the leading alignment gap. When the chosen region's start is
            // not aligned to this request (align > 8), `alloc_start` is advanced
            // past `region_start`; without returning `[region_start, alloc_start)`
            // every over-aligned allocation permanently leaks that slack, bleeding
            // the heap until allocations fail under window churn (the GUI heap is
            // far smaller and more churned than the kernel's, so it shows first).
            let front = alloc_start - region_start;
            if front > 0 {
                a.add_free_region(region_start, front);
            }
            let excess = region_end - alloc_end;
            if excess > 0 {
                a.add_free_region(alloc_end, excess);
            }
            let used = HEAP_USED.fetch_add(size, Ordering::Relaxed) + size;
            if used > HEAP_PEAK.load(Ordering::Relaxed) {
                HEAP_PEAK.store(used, Ordering::Relaxed);
            }
            alloc_start as *mut u8
        } else {
            null_mut()
        }
    }

    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        let (size, _) = LinkedListAllocator::size_align(layout);
        let mut a = self.lock();
        a.ensure_init();
        a.add_free_region(ptr as usize, size);
        HEAP_USED.fetch_sub(size, Ordering::Relaxed);
    }
}

fn align_up(addr: usize, align: usize) -> usize {
    (addr + align - 1) & !(align - 1)
}

#[global_allocator]
static ALLOCATOR: Locked<LinkedListAllocator> = Locked::new(LinkedListAllocator::new());

#[alloc_error_handler]
fn alloc_error(layout: Layout) -> ! {
    // Report live/peak/heap-size + the failed request WITHOUT allocating (we're
    // out of memory). At OOM: used ≈ heap_size ⇒ a real leak; used ≪ heap_size ⇒
    // fragmentation. This tells leak from fragmentation in one line.
    fn emit_kv(label: &[u8], v: usize) {
        sys::write(sys::STDERR, label);
        let mut buf = [0u8; 20];
        let mut i = buf.len();
        let mut n = v;
        if n == 0 {
            i -= 1;
            buf[i] = b'0';
        }
        while n > 0 {
            i -= 1;
            buf[i] = b'0' + (n % 10) as u8;
            n /= 10;
        }
        sys::write(sys::STDERR, &buf[i..]);
    }
    sys::write(sys::STDERR, b"\r\n[gui] out of memory:");
    emit_kv(b" used=", HEAP_USED.load(Ordering::Relaxed));
    emit_kv(b" peak=", HEAP_PEAK.load(Ordering::Relaxed));
    emit_kv(b" heap=", HEAP_SIZE);
    emit_kv(b" req=", layout.size());
    sys::write(sys::STDERR, b"\r\n");
    sys::exit(102)
}
