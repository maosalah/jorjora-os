//! MikroOS windowd — window manager (placement, focus, decorations).
//! GUI Phase 1 scaffold: registers, logs, and idles. Real logic lands in the
//! next steps (event routing / window management / app UI over the compositor).
#![no_std]
#![no_main]
#![feature(alloc_error_handler)]

extern crate alloc;

/// Heap size for this lightweight GUI binary (see rt.rs).
pub const GUI_HEAP_SIZE: usize = 2 * 1024 * 1024;

use mikro_gui::sys;
#[path = "../../src/rt.rs"]
mod rt;

#[no_mangle]
pub extern "C" fn rust_main(_argc: usize, _argv: *const *const u8) -> i32 {
    sys::debug(b"[windowd] online (window manager (placement, focus, decorations))");
    loop {
        sys::r#yield();
    }
}
