//! MikroOS - Microkernel Operating System
//! 
//! A lightweight microkernel OS with focus on:
//! - Clean microkernel architecture
//! - Process and thread management
//! - Virtual file system
//! - Memory management
//!
//! Two architectures share this crate:
//! - `x86_64`: the full kernel (everything below), booted by `bootloader` 0.9.
//! - `aarch64`: the port in progress (`arm64/`), booted directly by QEMU's
//!   `virt` machine so Apple Silicon hosts run it under HVF instead of TCG.
//!   See `docs/arm64-port.md`.

#![no_std]
#![no_main]
#![cfg_attr(target_arch = "x86_64", feature(abi_x86_interrupt))]
#![cfg_attr(target_arch = "x86_64", feature(alloc_error_handler))]

extern crate alloc;

// aarch64: the stand-ins for the two x86-only crates the shared code is
// written against (see their crate docs).
#[cfg(target_arch = "aarch64")]
extern crate mikro_x86_shim as x86_64;
#[cfg(target_arch = "aarch64")]
extern crate mikro_bootinfo as bootloader;

#[cfg(target_arch = "aarch64")]
pub mod arm64;

pub mod kernel;
pub mod drivers;
pub mod console;
pub mod shell;
pub mod servers;
pub mod user;

#[cfg(target_arch = "x86_64")]
use core::panic::PanicInfo;
use bootloader::BootInfo;
#[cfg(not(feature = "test_mode"))]
use alloc::format;

/// x86_64 entry, reached two ways (replaces `bootloader::entry_point!`):
/// - `bootloader` 0.9 (legacy BIOS): `rdi = &BootInfo`; `rsi`/`rdx` hold
///   whatever its context switch left there.
/// - the MikroOS UEFI loader (`crates/mikro-uefi-boot`), which recreates the
///   same environment and adds `rsi = HANDOFF_MAGIC`, `rdx = &Handoff`
///   (`mikro_handoff`). Only the magic makes `rdx` trusted.
///
/// The SysV ABI delivers rdi/rsi/rdx as the first three arguments.
#[cfg(target_arch = "x86_64")]
#[no_mangle]
pub extern "C" fn _start(boot_info: &'static BootInfo, magic: u64, handoff: u64) -> ! {
    kernel_main(boot_info, magic, handoff)
}

/// Kernel main entry point
#[cfg(target_arch = "x86_64")]
fn kernel_main(boot_info: &'static BootInfo, magic: u64, handoff: u64) -> ! {
    // Seed the stack-protector guard before anything that returns runs (see
    // kernel::canary). kernel_main never returns, so its own frame is safe.
    kernel::canary::install_guard(kernel::canary::boot_guard_value());
    let handoff = if magic == mikro_handoff::HANDOFF_MAGIC {
        handoff as *const mikro_handoff::Handoff
    } else {
        core::ptr::null()
    };
    unsafe { kernel::handoff::install(handoff, boot_info.physical_memory_offset) };
    kernel::handoff::log_summary();

    #[cfg(feature = "test_mode")]
    {
        // Bring up only what tests need (serial + heap), run the suite, and
        // exit QEMU.  Launched via `cargo run --features test_mode`.
        kernel::init(boot_info);
        kernel::testing::run_all();
    }

    #[cfg(not(feature = "test_mode"))]
    {
        run_kernel(boot_info)
    }
}

/// Normal boot sequence.
#[cfg(not(feature = "test_mode"))]
pub(crate) fn run_kernel(boot_info: &'static BootInfo) -> ! {
    serial_println!("[MikroOS] Booting...");
    
    // Initialize kernel subsystems
    kernel::init(boot_info);
    // Kernel symbol table for symbolized panic backtraces (the bootloader keeps
    // the kernel ELF, .symtab included, in memory — see klog::ksyms).
    kernel::klog::ksyms::init(boot_info);
    
    serial_println!("[MikroOS] Kernel initialized successfully!");
    
    // Initialize network stack
    serial_println!("[MikroOS] Initializing network...");
    drivers::network::init();
    // The NIC + DHCP come up after the boot configuration is read (`net=`);
    // see bring_up_nic() below.

    // Initialize driver framework and hot-plug subsystem
    serial_println!("[MikroOS] Initializing driver framework...");
    drivers::framework::init();
    drivers::hotplug::init();
    serial_println!("[MikroOS] Driver framework ready");

    // Initialize ATA disk driver
    serial_println!("[MikroOS] Initializing disk driver...");
    let disk_ready = drivers::ata::init();
    if disk_ready {
        serial_println!("[MikroOS] Disk driver ready");
        // R6 async-completion self-check: read sector 0 via the interrupt-driven path
        // (waits on the ATA completion IRQ) and via the polled path, and confirm the
        // bytes match — proving the IRQ-driven read returns correct data. Read-only;
        // does not touch the production fsd/persist paths.
        {
            let mut a = [0u8; 512];
            let mut b = [0u8; 512];
            match (drivers::ata::read_sector_irq(0, &mut a), drivers::ata::read_sector(0, &mut b)) {
                (Ok(via_irq), Ok(())) => serial_println!(
                    "[ata-irq] interrupt-driven read of LBA0 OK: {} bytes, matches polled read = {}, completed_via_irq = {}",
                    a.len(), a == b, via_irq
                ),
                (r1, r2) => serial_println!("[ata-irq] self-check skipped (irq={:?} polled={:?})", r1, r2),
            }
        }
    } else {
        serial_println!("[MikroOS] No disk found (using RAM only)");
    }
    
    // Replay the write-ahead journal BEFORE MikroFS reads its superblock and
    // file table: recovered sectors must be on disk when they're loaded (and
    // MikroFS's own early writes, incl. format, must go through the WAL).
    if disk_ready {
        serial_println!("[MikroOS] Initializing journal...");
        servers::journal::init();
    }

    // Initialize persistent filesystem
    serial_println!("[MikroOS] Initializing persistent filesystem...");
    let mikrofs_ready = disk_ready && servers::mikrofs::init();
    if mikrofs_ready {
        serial_println!("[MikroOS] Persistent filesystem ready");
    } else {
        serial_println!("[MikroOS] Persistent filesystem not available");
    }
    
    // Mount hard drive at /hd and load persistent files
    if mikrofs_ready {
        mount_hard_drive();
    }

    // Boot configuration: built-in defaults < compile-time MIKRO_BOOT_CMDLINE <
    // /etc/boot.conf, plus the failed-boot counter that forces safe mode
    // (kernel::bootcfg, docs/boot.md). Everything optional below obeys it.
    kernel::bootcfg::load(mikrofs_ready);

    if kernel::bootcfg::smp_enabled() {
        serial_println!("[MikroOS] SMP init...");
        kernel::smp::init();
    } else {
        serial_println!("[MikroOS] SMP disabled by boot config; staying on the BSP");
    }

    if kernel::bootcfg::net_enabled() {
        bring_up_nic();
    } else {
        serial_println!("[MikroOS] NIC/DHCP skipped (boot config net=off)");
    }
    serial_println!("[MikroOS] Network ready");

    // Load persisted user accounts from /etc/shadow (hydrated by the mount above).
    // First boot / missing file → keep bootstrap defaults and write a fresh copy.
    if mikrofs_ready {
        kernel::users::load_from_disk();
    }

    // The desktop shell (compositor + its in-process Settings) runs as the
    // system service user and persists its settings to this file. With
    // per-process file permissions it must OWN the file — a root-owned copy
    // (fresh boot, or rehydrated from a pre-ownership disk entry) made every
    // Settings change silently fail to save.
    {
        const DESKTOP_CONF: &str = "/etc/system/desktop.conf";
        const DESKTOP_UID: u32 = 1; // SecurityContext::service
        let mut fs = servers::filesystem::FILESYSTEM.lock();
        let _ = fs.create_dir_all("/etc/system");
        if !fs.exists(DESKTOP_CONF) {
            let _ = fs.create_file("/etc/system", "desktop.conf");
        }
        if fs.stat(DESKTOP_CONF).map_or(false, |i| i.owner_uid != DESKTOP_UID) {
            let _ = fs.set_owner(DESKTOP_CONF, DESKTOP_UID, DESKTOP_UID);
            let _ = fs.set_mode(DESKTOP_CONF, 0o644);
        }
        // Persistent fallback for screenshots (see the compositor's
        // SCREENSHOT_FALLBACK_DIR), owned by the desktop service.
        const SHOTS: &str = "/var/desktop/Screenshots";
        let _ = fs.create_dir_all(SHOTS);
        for d in ["/var/desktop", SHOTS] {
            if fs.stat(d).map_or(false, |i| i.owner_uid != DESKTOP_UID) {
                let _ = fs.set_owner(d, DESKTOP_UID, DESKTOP_UID);
                let _ = fs.set_mode(d, 0o755);
            }
        }
    }

    // Read the real-time clock (CMOS RTC) for wall-clock time + file mtimes.
    drivers::rtc::init();
    kernel::klog::crashdump::set_boot_time(drivers::rtc::unix_secs());
    // A crash block left on disk by the previous boot's panic handler is copied
    // to /var/crash/<time>.txt and reported (klog::crashdump).
    kernel::klog::crashdump::recover(mikrofs_ready);
    prepare_log_dirs();

    // R8: initialise the vDSO shared time page (wall-clock seeded from the RTC) so
    // userspace can read tick/uptime/clock without a ring transition. Mapped RO into
    // every process at creation; updated by the timer ISR.
    kernel::vdso::init(drivers::rtc::unix_secs());

    // Filesystem integrity check on boot (read-only): validate superblock + per
    // -entry CRC32s and report. Repair is left to an explicit `fsck` command.
    if mikrofs_ready {
        let r = servers::mikrofs::fsck(false);
        if r.clean() {
            serial_println!("[MikroOS] fsck: clean ({} files)", r.used);
        } else {
            serial_println!(
                "[MikroOS] fsck: ISSUES (files={} corrupt={} bad_sb={} bad_magic={}) — run `fsck --repair`",
                r.used, r.corrupt, r.bad_superblock, r.bad_magic
            );
        }
    }

    // Initialize mount manager
    serial_println!("[MikroOS] Initializing mount manager...");
    servers::mount::init();

    // Initialize filesystem quotas, then restore the persisted table from disk
    // (limits + usage survive reboot; no-op on a disk with no quota table).
    serial_println!("[MikroOS] Initializing quotas...");
    servers::quota::init();
    if mikrofs_ready {
        servers::quota::restore();
    }
    
    // Install built-in programs to /bin
    serial_println!("[MikroOS] Installing built-in programs...");
    kernel::executor::install_programs();
    
    // Display welcome screen
    console::print_welcome();
    
    serial_println!("[MikroOS] Shell starting...");
    
    // Start the shell
    shell::start();

    // Bring up the Bochs/QEMU VBE linear framebuffer BEFORE launching user
    // processes (once the first timer tick dispatches a Ring-3 process the
    // kernel boot thread is taken over noreturn, so anything after never runs).
    // The kernel only clears the screen to a placeholder; the Ring-3 compositor
    // (/system/compositor, autostarted) composes the actual desktop via the
    // framebuffer syscalls.
    serial_println!("[MikroOS] Probing for a battery...");
    drivers::battery::init();

    serial_println!("[MikroOS] Initializing audio (AC97)...");
    drivers::ac97::init();

    serial_println!("[MikroOS] Initializing framebuffer...");
    if drivers::framebuffer::init() {
        drivers::framebuffer::clear(drivers::framebuffer::rgb(24, 24, 28));
        drivers::mouse::init();
        serial_println!("[MikroOS] Framebuffer up; compositor will compose the desktop");
    } else {
        serial_println!("[MikroOS] Framebuffer unavailable (text mode retained)");
    }
    drivers::xhci::init(); // USB: PCI scan, xHCI bring-up, HID keyboard/mouse/tablet

    // Service units from /etc/services/*.conf (override/extend the built-ins),
    // then boot.conf's services.enable/disable on top.
    kernel::serviced::load_units();
    kernel::bootcfg::apply_service_overrides();
    drivers::serial::console_init(kernel::bootcfg::serial_console_enabled());

    serial_println!("[MikroOS] Launching init process...");
    x86_64::instructions::interrupts::without_interrupts(|| {
        match kernel::executor::launch_init_process() {
            Some(pid) => kernel::syscall::env_set_default(pid as kernel::scheduler::ProcessId),
            None => serial_println!("[MikroOS] WARNING: init process was not launched"),
        }
        kernel::serviced::SERVICE_DAEMON.lock().start_autostart_services();
        serial_println!("[MikroOS] Entering idle loop");
    });


    // Idle loop
    kernel::scheduler::idle_loop()
}

/// `/var/log` belongs to the log service (`logd` runs as the system service
/// user, uid 1); `/var/crash` to root. Re-asserted every boot because a fresh
/// or rehydrated tree may lack them or carry root ownership.
#[cfg(not(feature = "test_mode"))]
fn prepare_log_dirs() {
    const SERVICE_UID: u32 = 1;
    let mut fs = servers::filesystem::FILESYSTEM.lock();
    let _ = fs.create_dir_all("/var/log");
    let _ = fs.set_mode("/var", 0o755);
    let _ = fs.set_owner("/var/log", SERVICE_UID, SERVICE_UID);
    let _ = fs.set_mode("/var/log", 0o755);
    for f in ["kernel.log", "kernel.log.1", "kernel.log.2", "kernel.log.3"] {
        let p = format!("/var/log/{}", f);
        if fs.exists(&p) {
            let _ = fs.set_owner(&p, SERVICE_UID, SERVICE_UID);
        }
    }
}

/// Bring up the real RTL8139 NIC (PCI probe + DMA) and run DHCP. If present,
/// adopt its burned-in hardware MAC for eth0.
#[cfg(not(feature = "test_mode"))]
fn bring_up_nic() {
    if drivers::rtl8139::init() {
        if let Some(mac) = drivers::rtl8139::mac() {
            drivers::network::set_eth0_mac(drivers::network::MacAddress(mac));
        }
        // Acquire an IP via DHCP. The exchange spin-polls the NIC and uses the
        // PIT for its timeouts, so enable interrupts for the duration; mark a
        // command active first so the timer only ticks (no user process exists
        // yet, but this keeps the scheduler from being driven from boot).
        let prev = shell::set_command_active(true);
        x86_64::instructions::interrupts::enable();
        let leased = drivers::network::dhcp_configure();
        x86_64::instructions::interrupts::disable();
        shell::set_command_active(prev);
        if !leased {
            serial_println!("[MikroOS] DHCP failed; keeping static 10.0.2.15");
        }
    }
}

/// Mount the persistent root filesystem: hydrate the in-memory VFS from the
/// on-disk MikroFS so the whole tree (except synthetic /dev, /proc, /sys and the
/// rebuilt /bin) is restored from disk at boot.
#[cfg(not(feature = "test_mode"))]
fn mount_hard_drive() {
    use servers::{
        filesystem::{FileType, FILESYSTEM, VirtualFilesystem},
        mikrofs::{self, FileAttributes},
    };

    serial_println!("[MikroOS] Mounting persistent root filesystem...");

    let mut entries = mikrofs::list_entries_with_attrs();
    let entry_count = entries.len();

    entries.sort_by(|a, b| {
        let depth_a = a.name.matches('/').count();
        let depth_b = b.name.matches('/').count();
        depth_a
            .cmp(&depth_b)
            .then_with(|| b.is_dir.cmp(&a.is_dir))
            .then_with(|| a.name.cmp(&b.name))
    });

    let mut loaded_files = 0usize;
    let mut loaded_dirs = 0usize;
    // Hardlinks are hydrated in a second pass so their canonical (a regular
    // file) is already loaded; each holds its canonical path as its data.
    let mut deferred_hardlinks: alloc::vec::Vec<alloc::string::String> = alloc::vec::Vec::new();

    for entry in entries {
        let name = entry.name.trim_matches('/');
        if name.is_empty() {
            continue;
        }

        if entry.is_hardlink {
            deferred_hardlinks.push(alloc::string::String::from(name));
            continue;
        }

        if !entry.is_dir && entry.size == 0 && (name == ".keep" || name.ends_with("/.keep")) {
            if let Some(pos) = name.rfind('/') {
                let legacy_dir = format!("/{}", &name[..pos]);
                let mut fs = FILESYSTEM.lock();
                if fs.create_dir_all(&legacy_dir).is_ok() {
                    loaded_dirs += 1;
                }
            }
            continue;
        }

        let full_path = format!("/{}", name);
        let mut fs = FILESYSTEM.lock();

        if entry.is_dir {
            let _ = fs.create_dir_all(&full_path);
            apply_persistent_attrs(&mut fs, &full_path, &entry.attrs);
            loaded_dirs += 1;
            continue;
        }

        if entry.is_symlink {
            // Recreate the symlink node from its stored target.
            if let Some(pos) = name.rfind('/') {
                let parent_path = format!("/{}", &name[..pos]);
                let _ = fs.create_dir_all(&parent_path);
            }
            let (parent, filename): (&str, &str) = if let Some(pos) = full_path.rfind('/') {
                (&full_path[..pos], &full_path[pos + 1..])
            } else {
                ("/", name)
            };
            let parent = if parent.is_empty() { "/" } else { parent };
            let target = mikrofs::read_file(name)
                .map(|c| alloc::string::String::from_utf8_lossy(&c).into_owned())
                .unwrap_or_default();
            let _ = fs.create_symlink(parent, filename, &target);
            loaded_files += 1;
            continue;
        }

        if let Some(pos) = name.rfind('/') {
            let parent_path = format!("/{}", &name[..pos]);
            let _ = fs.create_dir_all(&parent_path);
        }

        let (parent, filename): (&str, &str) = if let Some(pos) = full_path.rfind('/') {
            (&full_path[..pos], &full_path[pos + 1..])
        } else {
            ("/", name)
        };
        let parent: &str = if parent.is_empty() { "/" } else { parent };

        let _ = fs.create_file(parent, filename);
        if let Ok(content) = mikrofs::read_file(name) {
            let _ = fs.write_file(&full_path, &content);
        }
        apply_persistent_attrs(&mut fs, &full_path, &entry.attrs);
        loaded_files += 1;
    }

    // Second pass: recreate hardlinks now that their canonicals are loaded.
    for name in deferred_hardlinks {
        let full_path = format!("/{}", name);
        let (parent, filename): (&str, &str) = if let Some(pos) = full_path.rfind('/') {
            (&full_path[..pos], &full_path[pos + 1..])
        } else {
            ("/", name.as_str())
        };
        let parent = if parent.is_empty() { "/" } else { parent };
        let canonical = mikrofs::read_file(&name)
            .map(|c| alloc::string::String::from_utf8_lossy(&c).into_owned())
            .unwrap_or_default();
        let mut fs = FILESYSTEM.lock();
        let _ = fs.create_dir_all(parent);
        if fs.create_hardlink(parent, filename, &canonical).is_ok() {
            loaded_files += 1;
        }
    }

    serial_println!(
        "[MikroOS] Persistent root mounted ({} entries, {} files, {} directories restored from disk)",
        entry_count,
        loaded_files,
        loaded_dirs
    );

    fn apply_persistent_attrs(fs: &mut VirtualFilesystem, path: &str, attrs: &FileAttributes) {
        let _ = fs.set_hidden(path, attrs.hidden);
        if attrs.locked {
            let _ = fs.lock_file(path);
        }
        let is_dir = fs.stat(path).map_or(false, |i| i.file_type == FileType::Directory);
        match attrs.owner {
            // Exact mode + ownership as persisted.
            Some(o) => {
                let _ = fs.set_mode(path, o.mode);
                let _ = fs.set_owner(path, o.uid, o.gid);
            }
            // Legacy entry (only r/w/x booleans on disk): never widen to
            // world-writable — write is owner-only, read/exec stay as recorded,
            // and directories are always searchable. Owner stays root.
            None => {
                let mut mode = 0u16;
                if attrs.read { mode |= 0o444; }
                if attrs.write { mode |= 0o200; }
                if attrs.execute || is_dir { mode |= 0o111; }
                let _ = fs.set_mode(path, mode);
            }
        }
        for tag in &attrs.tags {
            let _ = fs.add_tag(path, tag);
        }
    }
}

/// Panic handler
#[cfg(feature = "test_mode")]
#[cfg(target_arch = "x86_64")]
#[panic_handler]
fn panic(info: &PanicInfo) -> ! {
    kernel::testing::test_panic_handler(info)
}

/// Panic handler (A-6).
///
/// Order matters: interrupts off first, then mark the system as panicking (so
/// every later `serial_println!` bypasses the `SERIAL1` lock), stop the other
/// CPUs with an NMI broadcast, and emit the crash block on the raw UART. Only
/// after that do we *try* the VGA console — never block on its lock.
#[cfg(not(feature = "test_mode"))]
#[cfg(target_arch = "x86_64")]
#[panic_handler]
fn panic(info: &PanicInfo) -> ! {
    x86_64::instructions::interrupts::disable();
    let depth = kernel::klog::set_panicking();
    if depth > 0 {
        // Panic inside the panic path (or a second CPU panicking at once):
        // print the bare minimum and park.
        kernel::klog::nested_panic_report(info);
        kernel::klog::park_cpu();
    }
    kernel::klog::halt_other_cpus();
    kernel::klog::panic_report(info);

    if let Some(mut w) = drivers::vga::WRITER.try_lock() {
        use core::fmt::Write;
        let _ = write!(w, "\nKERNEL PANIC! ");
        if let Some(location) = info.location() {
            let _ = write!(w, "{}:{}", location.file(), location.line());
        }
        let _ = write!(w, "\nSee the serial log (MIKROOS-CRASH block).\n");
    }
    kernel::klog::park_cpu()
}

/// Memory allocation error handler (A-8).
///
/// A kernel-heap allocation failure happens on some kernel path that may hold
/// FILESYSTEM / PROCESS_MANAGER / SCHEDULER locks. The old handler killed a
/// victim and then sat in `hlt` forever *on that path*, leaving those locks held
/// and deadlocking the system silently. There is no way to resume the failed
/// allocation, so we log (lock-free), release the emergency reserve so the
/// panic path has headroom, and panic — which stops all CPUs and writes a
/// crash dump with the log ring and a backtrace of the allocating path.
#[cfg(target_arch = "x86_64")]
#[alloc_error_handler]
fn alloc_error_handler(layout: alloc::alloc::Layout) -> ! {
    let size = layout.size();
    let align = layout.align();
    serial_println!("[OOM] Kernel heap allocation failed: size={} align={}", size, align);
    if kernel::memory::allocator::release_oom_reserve() {
        serial_println!("[OOM] Released emergency heap reserve");
    }
    panic!("kernel heap exhausted (OOM): size={} align={}", size, align);
}
