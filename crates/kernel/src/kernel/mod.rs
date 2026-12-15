//! MikroOS Kernel Module
//! 
//! Core microkernel components:
//! - Scheduler (process/thread management)
//! - IPC (Inter-Process Communication)
//! - Memory Management
//! - Interrupt Handling

pub mod scheduler;
pub mod process;
pub mod process_lifecycle;
pub mod thread;
pub mod ipc;
pub mod shm;
pub mod memory;
#[cfg(target_arch = "x86_64")]
pub mod interrupts;
#[cfg(target_arch = "aarch64")]
#[path = "../arm64/kernel/interrupts.rs"]
pub mod interrupts;
pub mod irq_msg;
pub mod registry;
pub mod handles;
pub mod vdso;
pub mod clipboard;
#[cfg(target_arch = "x86_64")]
pub mod gdt;
#[cfg(target_arch = "aarch64")]
#[path = "../arm64/kernel/gdt.rs"]
pub mod gdt;
pub mod elf;
pub mod exec_sig;
pub mod executor;
pub mod security;
pub mod syscall;
pub mod usermode;
pub mod users;
pub mod serviced;
#[cfg(target_arch = "x86_64")]
pub mod apic;
#[cfg(target_arch = "aarch64")]
#[path = "../arm64/kernel/apic.rs"]
pub mod apic;
#[cfg(target_arch = "x86_64")]
pub mod ioapic;
#[cfg(target_arch = "aarch64")]
#[path = "../arm64/kernel/ioapic.rs"]
pub mod ioapic;
pub mod timer;
pub mod waitq;
pub mod spinlock;
#[cfg(target_arch = "x86_64")]
pub mod smp;
#[cfg(target_arch = "aarch64")]
#[path = "../arm64/kernel/smp.rs"]
pub mod smp;
#[cfg(target_arch = "x86_64")]
pub mod fpu;
#[cfg(target_arch = "aarch64")]
#[path = "../arm64/kernel/fpu.rs"]
pub mod fpu;
pub mod aslr;
pub mod rng;
pub mod audit;
pub mod canary;
pub mod seccomp;
pub mod sandbox;
pub mod modules;
pub mod klog;
pub mod acpi;
pub mod bootcfg;
pub mod handoff;
pub mod power;

#[cfg(feature = "test_mode")]
pub mod testing;

use bootloader::BootInfo;
use x86_64::VirtAddr;

/// Initialize the kernel
pub fn init(boot_info: &'static BootInfo) {
    crate::serial_println!("[kernel] GDT init...");
    // Initialize Global Descriptor Table
    gdt::init();
    
    crate::serial_println!("[kernel] Interrupts init...");
    // Initialize interrupts
    interrupts::init();
    
    crate::serial_println!("[kernel] Memory init...");
    // Initialize memory management
    let phys_mem_offset = VirtAddr::new(boot_info.physical_memory_offset);
    let mut mapper = unsafe { memory::init(phys_mem_offset) };
    let mut frame_allocator = unsafe {
        memory::BootInfoFrameAllocator::init(&boot_info.memory_map)
    };
    
    crate::serial_println!("[kernel] Heap init...");
    // Initialize heap
    memory::allocator::init_heap(&mut mapper, &mut frame_allocator)
        .expect("Heap initialization failed");
    memory::allocator::init_oom_reserve();

    // Install runtime memory manager hooks for later ELF/user mappings.
    memory::install_runtime_manager(phys_mem_offset, frame_allocator);
    
    crate::serial_println!("[kernel] Scheduler init...");
    // Initialize scheduler
    scheduler::init();

    crate::serial_println!("[kernel] Usermode bootstrap init...");
    // Initialize usermode bootstrap state (Ring 3 selectors, syscall gate readiness)
    usermode::init();
    
    crate::serial_println!("[kernel] Thread init...");
    // Initialize thread manager
    thread::init();
    
    crate::serial_println!("[kernel] IPC init...");
    // Initialize IPC system
    ipc::init();
    
    crate::serial_println!("[kernel] Security init...");
    // Initialize security subsystem
    security::init();
    
    crate::serial_println!("[kernel] Syscall init...");
    // Initialize syscall interface
    syscall::init();

    crate::serial_println!("[kernel] Users & auth init...");
    users::init();

    crate::serial_println!("[kernel] Service daemon init...");
    serviced::init();

    crate::serial_println!("[kernel] Memory protection init...");
    // Initialize memory protection
    memory::protection::init();

    crate::serial_println!("[kernel] CSPRNG / user-ASLR entropy init (no KASLR: see docs/boot.md)...");
    aslr::init();

    crate::serial_println!("[kernel] Stack canary init...");
    canary::init();

    crate::serial_println!("[kernel] FPU/SSE/AVX init...");
    fpu::init();

    crate::serial_println!("[kernel] CPU exploit-mitigation init (WP/SMEP/SMAP/UMIP)...");
    fpu::enable_cpu_protections();

    // aarch64 (QEMU `virt`) describes itself with a device tree, not ACPI.
    #[cfg(target_arch = "x86_64")]
    {
        crate::serial_println!("[kernel] ACPI table parse...");
        acpi::init(
            boot_info.memory_map.iter().map(|r| r.range.end_addr()).max().unwrap_or(0),
        );
    }

    crate::serial_println!("[kernel] APIC init...");
    apic::init();
    gdt::refresh_lapic_id(); // record the BSP's real APIC id in its KPCB

    crate::serial_println!("[kernel] IO-APIC routing...");
    ioapic::init();

    crate::serial_println!("[kernel] TSC / LAPIC timer calibration...");
    timer::init();

    // Before any user address space or AP exists (see gdt::install_stack_guards).
    gdt::install_stack_guards();

    // Normal boots defer AP bring-up until the boot configuration (/etc/boot.conf,
    // `smp=`) has been read from disk — see main.rs. test_mode has no config.
    #[cfg(feature = "test_mode")]
    {
        crate::serial_println!("[kernel] SMP init...");
        smp::init();
    }

    crate::serial_println!("[kernel] All subsystems initialized.");
}

/// حلقة التوقف
pub fn halt_loop() -> ! {
    loop {
        x86_64::instructions::hlt();
    }
}

/// إيقاف المقاطعات
pub fn disable_interrupts() {
    x86_64::instructions::interrupts::disable();
}

/// تمكين المقاطعات
pub fn enable_interrupts() {
    x86_64::instructions::interrupts::enable();
}
