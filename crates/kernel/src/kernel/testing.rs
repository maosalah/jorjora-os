//! In-kernel test harness.
//!
//! Bare-metal single-binary kernels can't reliably use `cargo test` together
//! with `-Z build-std` (the test harness build duplicates the `core` lang
//! items).  Instead this harness is compiled into the normal boot image behind
//! the `test_mode` cargo feature and launched with:
//!
//! ```text
//! cargo run --features test_mode
//! ```
//!
//! The kernel boots its minimal subsystems (serial + heap), runs the explicitly
//! registered test suite, reports pass/fail over the serial port, and exits
//! QEMU via the `isa-debug-exit` device.

/// Exit codes written to the `isa-debug-exit` port.
///
/// QEMU exits with `(code << 1) | 1`, so `Success` (0x10) yields process exit
/// code 33.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u32)]
pub enum QemuExitCode {
    Success = 0x10,
    Failed = 0x11,
}

/// Write `exit_code` to the `isa-debug-exit` I/O port (iobase=0xf4), causing
/// QEMU to terminate.
pub fn exit_qemu(exit_code: QemuExitCode) -> ! {
    use x86_64::instructions::port::Port;

    unsafe {
        let mut port = Port::new(0xf4);
        port.write(exit_code as u32);
    }

    // Only reached if `isa-debug-exit` is absent (e.g. real hardware).
    loop {
        x86_64::instructions::hlt();
    }
}

/// A single named test: `(name, function)`.  The function panics on failure.
pub type TestCase = (&'static str, fn());

/// Run every registered test, printing progress over serial, then exit QEMU.
pub fn run_all() -> ! {
    let suites: &[(&str, &[TestCase])] = &[
        ("allocator", crate::kernel::memory::allocator::TESTS),
        ("syscall", crate::kernel::syscall::TESTS),
        ("filesystem", crate::servers::filesystem::TESTS),
        ("handles", crate::kernel::handles::TESTS),
    ];

    let total: usize = suites.iter().map(|(_, t)| t.len()).sum();
    crate::serial_println!("\n[test] running {} kernel test(s)", total);

    let mut passed = 0usize;
    for (suite, cases) in suites {
        for (name, case) in *cases {
            crate::serial_print!("[test] {}::{} ... ", suite, name);
            case();
            crate::serial_println!("ok");
            passed += 1;
        }
    }

    crate::serial_println!("[test] result: {} passed; 0 failed", passed);
    exit_qemu(QemuExitCode::Success);
}

/// Panic handler used in `test_mode`: report the failing test and exit QEMU
/// with a non-zero status.
pub fn test_panic_handler(info: &core::panic::PanicInfo) -> ! {
    crate::serial_println!("FAILED");
    crate::serial_println!("[test] panic: {}", info);
    exit_qemu(QemuExitCode::Failed);
}
