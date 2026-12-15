//! Minimal Ring-3 runtime for MikroOS userland programs.
//!
//! Provides the process entry point, a panic handler, and a simple bump heap
//! allocator backed by a static `.bss` region (zero-filled by the kernel ELF
//! loader).  No `brk`/`mmap` syscall is required.

use core::alloc::{GlobalAlloc, Layout};
use core::cell::UnsafeCell;
use core::fmt::{self, Write};
use core::panic::PanicInfo;
use core::sync::atomic::{AtomicUsize, Ordering};

use crate::sys;

/// Minimal `core::fmt::Write` adapter that emits to stdout, so the panic
/// handler can print the full `PanicInfo` (message *and* source location).
struct StdoutWriter;

impl Write for StdoutWriter {
    fn write_str(&mut self, s: &str) -> fmt::Result {
        sys::write(sys::STDOUT, s.as_bytes());
        Ok(())
    }
}

// The user program entry point. `_start` reads argc/argv off the initial stack
// (see kernel/elf.rs build_initial_stack) and tail-calls into `rust_main`.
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
    sys::write(sys::STDERR, b"\r\n[rt] *** stack smashing detected ***: terminated\r\n");
    sys::exit(134)
}

#[panic_handler]
fn panic(info: &PanicInfo) -> ! {
    // Reset video attributes, then print the full panic info (message +
    // "src/...:line:col" location) so crashes are diagnosable on the console.
    let mut w = StdoutWriter;
    let _ = w.write_str("\x1b[0m\r\n[edit] ");
    let _ = write!(w, "{}", info);
    let _ = w.write_str("\r\n");
    sys::exit(101)
}

// ── Bump heap allocator ────────────────────────────────────────────────────

const HEAP_SIZE: usize = 512 * 1024;

#[repr(align(16))]
struct Heap(UnsafeCell<[u8; HEAP_SIZE]>);
unsafe impl Sync for Heap {}

static HEAP: Heap = Heap(UnsafeCell::new([0; HEAP_SIZE]));

struct BumpAllocator {
    next: AtomicUsize,
}

unsafe impl GlobalAlloc for BumpAllocator {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        let base = HEAP.0.get() as usize;
        let align = layout.align().max(1);
        loop {
            let cur = self.next.load(Ordering::Relaxed);
            let start = base + cur;
            let aligned = (start + align - 1) & !(align - 1);
            let new_off = aligned - base + layout.size();
            if new_off > HEAP_SIZE {
                return core::ptr::null_mut();
            }
            if self
                .next
                .compare_exchange(cur, new_off, Ordering::Relaxed, Ordering::Relaxed)
                .is_ok()
            {
                return aligned as *mut u8;
            }
        }
    }

    unsafe fn dealloc(&self, _ptr: *mut u8, _layout: Layout) {
        // Bump allocator: memory is reclaimed when the process exits.
    }
}

#[global_allocator]
static ALLOCATOR: BumpAllocator = BumpAllocator {
    next: AtomicUsize::new(0),
};

#[alloc_error_handler]
fn alloc_error(_layout: Layout) -> ! {
    sys::write(sys::STDERR, b"\r\n[edit] out of memory\r\n");
    sys::exit(102)
}
