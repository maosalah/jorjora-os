//! Orderly power-off and reboot.
//!
//! Both paths first bring the disk to a consistent state (see
//! [`sync_filesystems`]), then try the firmware-described mechanism before the
//! legacy/emulator fallbacks, logging every step to serial:
//!
//! * **Power-off**: ACPI S5 — enable ACPI mode via SMI_CMD if SCI_EN is clear,
//!   then write `SLP_TYPa | SLP_EN` to the FADT PM1a control block (and
//!   `SLP_TYPb` to PM1b if present), with the sleep-type values taken from the
//!   DSDT `\_S5_` package (`kernel::acpi`). Fallback: the QEMU/Bochs/VirtualBox
//!   ACPI ports (0x604, 0xB004, 0x4004), then halt.
//! * **Reboot**: the FADT reset register (I/O, MMIO or PCI-config space), then
//!   the 8042 keyboard-controller reset line, then a deliberate triple fault.
//!
//! # Orderly userspace shutdown
//! Before any of that, [`shutdown_step`] (driven by `SYS_POWER`, which re-runs
//! cooperatively every tick via SYS_RETRY so the rest of the system keeps
//! running) stops userspace:
//!
//! 1. The service manager stops (re)starting services.
//! 2. Every ordinary user process (not a service, not init, not the caller)
//!    gets SIGTERM.
//! 3. Services are stopped in **reverse dependency order** — a service is sent
//!    SIGTERM only once every live service that depends on it has exited (or
//!    its per-step budget of 1 s ran out).
//! 4. When everything is gone, or `shutdown.timeout` seconds (boot.conf,
//!    default 5) have passed, the survivors get SIGKILL and the caller
//!    proceeds to sync + power-off/reset.
//!
//! The direct paths ([`poweroff`]/[`reboot`] called from kernel context, e.g.
//! the kernel shell's `halt`) cannot wait, so they SIGTERM-then-SIGKILL
//! immediately ([`terminate_userspace_now`]).

use core::sync::atomic::{AtomicBool, Ordering};
use x86_64::instructions::port::Port;

use crate::kernel::acpi;

static SYNCED: AtomicBool = AtomicBool::new(false);
/// Userspace already stopped (staged or immediate).
static USERSPACE_DOWN: AtomicBool = AtomicBool::new(false);

use alloc::string::String;
use alloc::vec::Vec;
use crate::kernel::scheduler::ProcessId;

/// One service still to be stopped, in reverse dependency order.
struct SvcStop {
    name: String,
    pid: ProcessId,
    /// Tick SIGTERM was sent (0 = not yet).
    signalled_at: u64,
}

struct ShutdownState {
    caller: ProcessId,
    started: u64,
    deadline: u64,
    apps: Vec<ProcessId>,
    services: Vec<SvcStop>,
}

static SHUTDOWN: spin::Mutex<Option<ShutdownState>> = spin::Mutex::new(None);

fn alive(pid: ProcessId) -> bool {
    crate::kernel::scheduler::SCHEDULER
        .lock()
        .get_process(pid)
        .map_or(false, |p| p.state != crate::kernel::scheduler::ProcessState::Terminated)
}

fn sigterm(pid: ProcessId, escalate_at: u64) {
    let raised = crate::kernel::process::PROCESS_MANAGER
        .lock()
        .raise_signal(pid, mikro_abi::SIGTERM as u32, escalate_at);
    if raised {
        crate::kernel::scheduler::note_sig_deadline(escalate_at);
    }
}

/// Live user processes (thread-group leaders) other than init, `except` and
/// the supervised services.
fn user_processes(except: ProcessId, services: &[ProcessId]) -> Vec<ProcessId> {
    crate::kernel::scheduler::SCHEDULER
        .lock()
        .list_processes()
        .into_iter()
        .filter(|p| p.pid > 1 && p.pid != except && p.tgid == p.pid)
        .filter(|p| p.state != crate::kernel::scheduler::ProcessState::Terminated)
        .filter(|p| p.page_table_phys != 0)
        .map(|p| p.pid)
        .filter(|pid| !services.contains(pid))
        .collect()
}

/// One step of the orderly shutdown requested by `caller` (see the module
/// docs). Returns true once userspace is down and the caller may sync and
/// power off; false = call again later (the syscall returns SYS_RETRY).
pub fn shutdown_step(caller: ProcessId, reboot: bool) -> bool {
    if USERSPACE_DOWN.load(Ordering::Acquire) {
        return true;
    }
    let now = crate::kernel::interrupts::get_ticks();
    let mut guard = SHUTDOWN.lock();
    if guard.is_none() {
        let grace_s = crate::kernel::bootcfg::shutdown_timeout_secs() as u64;
        let deadline = now + grace_s * crate::kernel::interrupts::TIMER_FREQ_HZ;
        let order = crate::kernel::serviced::begin_shutdown();
        let svc_pids: Vec<ProcessId> = order.iter().map(|(_, p)| *p).collect();
        let apps = user_processes(caller, &svc_pids);
        crate::serial_println!(
            "[power] {} requested by pid={}: SIGTERM to {} process(es), stopping {} service(s) in reverse dependency order [{}], grace {} s",
            if reboot { "reboot" } else { "power-off" },
            caller,
            apps.len(),
            order.len(),
            order.iter().map(|(n, _)| n.as_str()).collect::<Vec<_>>().join(", "),
            grace_s
        );
        for &pid in &apps {
            sigterm(pid, deadline);
        }
        *guard = Some(ShutdownState {
            caller,
            started: now,
            deadline,
            apps,
            services: order
                .into_iter()
                .filter(|(_, pid)| *pid != caller)
                .map(|(name, pid)| SvcStop { name, pid, signalled_at: 0 })
                .collect(),
        });
    }
    let st = guard.as_mut().unwrap();
    st.apps.retain(|&p| alive(p));

    // Services: signal each once every service before it in the list (its
    // dependants) is gone or has had its 1 s step budget.
    let step = crate::kernel::interrupts::TIMER_FREQ_HZ;
    // Apps go first: services (which apps talk to) wait until the apps are
    // gone or half the grace period has passed.
    let half = st.started + (st.deadline - st.started) / 2;
    let mut blocked = !st.apps.is_empty() && now < half;
    for svc in st.services.iter_mut() {
        if !alive(svc.pid) {
            continue;
        }
        if svc.signalled_at == 0 {
            if blocked {
                break;
            }
            crate::serial_println!("[power] stopping service '{}' (pid={})", svc.name, svc.pid);
            sigterm(svc.pid, (now + step).min(st.deadline));
            svc.signalled_at = now;
        }
        if now.saturating_sub(svc.signalled_at) < step {
            blocked = true;
        }
    }
    st.services.retain(|s| alive(s.pid));

    if st.apps.is_empty() && st.services.is_empty() {
        crate::serial_println!("[power] userspace stopped cleanly");
        USERSPACE_DOWN.store(true, Ordering::Release);
        *guard = None;
        return true;
    }
    if now >= st.deadline {
        let mut victims: Vec<ProcessId> = st.apps.clone();
        victims.extend(st.services.iter().map(|s| s.pid));
        crate::serial_println!("[power] grace period over: SIGKILL {} process(es) {:?}", victims.len(), victims);
        let caller = st.caller;
        *guard = None;
        drop(guard);
        for pid in victims {
            if pid != caller {
                crate::kernel::scheduler::terminate_process_with_exit(pid, -(mikro_abi::SIGKILL));
            }
        }
        USERSPACE_DOWN.store(true, Ordering::Release);
        return true;
    }
    false
}

/// Immediate userspace stop for the direct power paths (no caller process
/// that could wait): stop service restarts, SIGTERM + SIGKILL every user
/// process except the one currently executing on this CPU.
pub fn terminate_userspace_now() {
    if USERSPACE_DOWN.swap(true, Ordering::AcqRel) {
        return;
    }
    let current = crate::kernel::usermode::current_user_tid().map(|(_, p)| p).unwrap_or(0);
    let order = crate::kernel::serviced::begin_shutdown();
    let svc_pids: Vec<ProcessId> = order.iter().map(|(_, p)| *p).collect();
    let mut victims = user_processes(current, &svc_pids);
    // Services last, dependants first.
    victims.extend(svc_pids.into_iter().filter(|&p| p != current));
    crate::serial_println!("[power] immediate shutdown: terminating {} process(es)", victims.len());
    for pid in victims {
        crate::kernel::scheduler::terminate_process_with_exit(pid, -(mikro_abi::SIGTERM));
    }
}

/// Bounded spin-acquire of a spin mutex: `None` if it stays held (e.g. by a
/// CPU that can no longer make progress), so shutdown never deadlocks.
fn try_lock_for<T>(m: &'static spin::Mutex<T>, spins: u32) -> Option<spin::MutexGuard<'static, T>> {
    for _ in 0..spins {
        if let Some(g) = m.try_lock() {
            return Some(g);
        }
        core::hint::spin_loop();
    }
    None
}

fn delay(iters: u32) {
    for _ in 0..iters {
        // Port 0x80 (POST code) writes take ~1 µs each on real hardware.
        unsafe { Port::<u8>::new(0x80).write(0) };
    }
}

/// Make the on-disk state consistent and stop all further disk writes.
///
/// 1. Mark the boot as clean (boot counter) and persist the quota table — both
///    write through MikroFS, so they must happen before the barrier.
/// 2. Take the MikroFS lock (waits for any in-flight file write), then the
///    journal lock (same order as the write path), commit any open journal
///    transaction, and keep both locks for the rest of the machine's life.
/// 3. `ata::quiesce_for_poweroff`: issue ATA FLUSH CACHE and keep the channel
///    locked, which also blocks the Ring-3 fsd's raw block writes (fsd's own
///    writes are write-through per sector and covered by its journal).
///
/// Idempotent. Interrupts must already be disabled.
pub fn sync_filesystems() {
    if SYNCED.swap(true, Ordering::AcqRel) {
        return;
    }
    if !crate::drivers::ata::is_present() {
        crate::serial_println!("[power] sync: no disk present (RAM-only), nothing to flush");
        return;
    }
    crate::serial_println!("[power] sync: step 1/3 boot counter + quota table");
    crate::kernel::bootcfg::note_clean_shutdown();
    if crate::servers::mikrofs::MIKROFS.try_lock().map_or(false, |m| m.is_initialized()) {
        crate::servers::quota::persist();
    }

    crate::serial_println!("[power] sync: step 2/3 MikroFS + journal barrier");
    match try_lock_for(&crate::servers::mikrofs::MIKROFS, 50_000_000) {
        Some(g) => core::mem::forget(g),
        None => crate::serial_println!("[power] sync: WARNING MikroFS lock busy; proceeding without it"),
    }
    match try_lock_for(&crate::servers::journal::JOURNAL, 50_000_000) {
        Some(mut j) => {
            match j.commit() {
                Ok(()) => crate::serial_println!("[power] sync: journal committed (no open transaction left)"),
                Err(e) => crate::serial_println!("[power] sync: journal commit FAILED: {}", e),
            }
            core::mem::forget(j);
        }
        None => crate::serial_println!("[power] sync: WARNING journal lock busy; skipped commit"),
    }

    crate::serial_println!("[power] sync: step 3/3 ATA FLUSH CACHE + channel lock");
    if crate::drivers::ata::quiesce_for_poweroff() {
        crate::serial_println!("[power] sync: disk cache flushed");
    } else {
        crate::serial_println!("[power] sync: WARNING disk flush reported an error");
    }
}

// ── Power-off ────────────────────────────────────────────────────────────────

const SLP_EN: u16 = 1 << 13;
const SLP_TYP_MASK: u16 = 0b111 << 10;
const SCI_EN: u16 = 1;

/// Ensure the chipset is in ACPI mode (SCI_EN set); returns true if it is.
fn acpi_enable(f: &acpi::FadtInfo) -> bool {
    let mut cnt = Port::<u16>::new(f.pm1a_cnt as u16);
    if unsafe { cnt.read() } & SCI_EN != 0 {
        return true;
    }
    if f.smi_cmd == 0 || f.acpi_enable == 0 {
        // No SMI command port: the platform is hardware-ACPI only.
        return true;
    }
    crate::serial_println!("[power] ACPI: enabling ACPI mode (SMI_CMD {:#x} <- {:#x})", f.smi_cmd, f.acpi_enable);
    unsafe { Port::<u8>::new(f.smi_cmd as u16).write(f.acpi_enable) };
    for _ in 0..3000 {
        if unsafe { cnt.read() } & SCI_EN != 0 {
            return true;
        }
        delay(1000);
    }
    false
}

fn try_acpi_s5() {
    let f = match acpi::fadt() {
        Some(f) if f.pm1a_cnt != 0 && f.pm1a_cnt <= 0xFFFF => f,
        _ => {
            crate::serial_println!("[power] ACPI S5: no usable FADT PM1a control block; skipping");
            return;
        }
    };
    let (typa, typb) = match acpi::s5_sleep_type() {
        Some(t) => t,
        None => {
            crate::serial_println!("[power] ACPI S5: no \\_S5 package in DSDT; skipping");
            return;
        }
    };
    if !acpi_enable(&f) {
        crate::serial_println!("[power] ACPI S5: SCI_EN never came up; trying S5 anyway");
    }
    crate::serial_println!(
        "[power] ACPI S5: PM1a_CNT {:#x} <- SLP_TYPa={} | SLP_EN{}",
        f.pm1a_cnt, typa,
        if f.pm1b_cnt != 0 { " (+PM1b)" } else { "" }
    );
    unsafe {
        let mut a = Port::<u16>::new(f.pm1a_cnt as u16);
        let va = (a.read() & !SLP_TYP_MASK) | ((typa as u16) << 10) | SLP_EN;
        if f.pm1b_cnt != 0 && f.pm1b_cnt <= 0xFFFF {
            let mut b = Port::<u16>::new(f.pm1b_cnt as u16);
            let vb = (b.read() & !SLP_TYP_MASK) | ((typb as u16) << 10) | SLP_EN;
            a.write(va);
            b.write(vb);
        } else {
            a.write(va);
        }
    }
    delay(100_000);
    crate::serial_println!("[power] ACPI S5: still running after S5 request");
}

/// Flush the disks and power the machine off. Never returns.
pub fn poweroff() -> ! {
    terminate_userspace_now();
    x86_64::instructions::interrupts::disable();
    crate::serial_println!("[power] power-off requested");
    sync_filesystems();
    #[cfg(target_arch = "aarch64")]
    crate::arm64::psci::system_off();
    try_acpi_s5();
    crate::serial_println!("[power] fallback: QEMU/Bochs/VirtualBox ACPI ports");
    unsafe {
        Port::<u16>::new(0x604).write(0x2000); // QEMU q35 / i440fx (>= 2.0)
        delay(10_000);
        Port::<u16>::new(0xB004).write(0x2000); // Bochs / older QEMU
        delay(10_000);
        Port::<u16>::new(0x4004).write(0x3400); // VirtualBox
        delay(10_000);
    }
    crate::serial_println!("[power] power-off failed; halting (safe to switch off)");
    loop {
        x86_64::instructions::interrupts::disable();
        x86_64::instructions::hlt();
    }
}

// ── Reboot ───────────────────────────────────────────────────────────────────

fn write_gas_u8(g: &acpi::Gas, value: u8) -> bool {
    match g.space {
        // System I/O.
        1 if g.address <= 0xFFFF => {
            unsafe { Port::<u8>::new(g.address as u16).write(value) };
            true
        }
        // System memory, through the physical-memory window.
        0 => {
            let off = crate::kernel::memory::get_phys_offset();
            if off == 0 || g.address == 0 {
                return false;
            }
            unsafe { core::ptr::write_volatile((off + g.address) as *mut u8, value) };
            true
        }
        // PCI configuration space of bus 0: address = dev<<32 | fn<<16 | offset.
        2 => {
            let dev = ((g.address >> 32) & 0x1F) as u32;
            let func = ((g.address >> 16) & 0x7) as u32;
            let reg = (g.address & 0xFF) as u32;
            let cfg = 0x8000_0000 | (dev << 11) | (func << 8) | (reg & 0xFC);
            unsafe {
                Port::<u32>::new(0xCF8).write(cfg);
                Port::<u8>::new(0xCFC + (reg & 3) as u16).write(value);
            }
            true
        }
        _ => false,
    }
}

/// Flush the disks and reset the machine. Never returns.
pub fn reboot() -> ! {
    terminate_userspace_now();
    x86_64::instructions::interrupts::disable();
    crate::serial_println!("[power] reboot requested");
    sync_filesystems();
    #[cfg(target_arch = "aarch64")]
    crate::arm64::psci::system_reset();

    match acpi::fadt() {
        Some(f) if f.reset_supported => {
            crate::serial_println!(
                "[power] reboot: step 1 FADT reset register (space={} addr={:#x} <- {:#x})",
                f.reset_reg.space, f.reset_reg.address, f.reset_value
            );
            if write_gas_u8(&f.reset_reg, f.reset_value) {
                delay(100_000);
            }
            crate::serial_println!("[power] reboot: FADT reset register had no effect");
        }
        _ => crate::serial_println!("[power] reboot: step 1 skipped (FADT has no reset register)"),
    }

    crate::serial_println!("[power] reboot: step 2 8042 keyboard-controller reset (0x64 <- 0xFE)");
    unsafe {
        let mut status = Port::<u8>::new(0x64);
        for _ in 0..100_000 {
            if status.read() & 0x02 == 0 {
                break; // input buffer empty
            }
        }
        status.write(0xFE);
    }
    delay(100_000);

    crate::serial_println!("[power] reboot: step 3 triple fault (empty IDT + int3)");
    #[cfg(target_arch = "x86_64")]
    unsafe {
        let null_idt = x86_64::structures::DescriptorTablePointer {
            limit: 0,
            base: x86_64::VirtAddr::new(0),
        };
        x86_64::instructions::tables::lidt(&null_idt);
        core::arch::asm!("int3", options(nomem, nostack));
    }
    loop {
        x86_64::instructions::hlt();
    }
}
