//! MikroOS System Call Interface
//!
//! Provides the syscall mechanism for user processes to request kernel services.
//! Uses a numbered syscall convention similar to Linux.

use core::arch::asm;
use core::sync::atomic::{AtomicU64, Ordering};

use alloc::string::String;

use super::scheduler::ProcessId;
use super::security::SECURITY;
use crate::servers::filesystem::FsError;

mod abi;
pub use abi::*;
mod copy;
mod fd;
use fd::*;
mod path;
pub use path::{inherit_process_cwd, set_process_cwd};
use path::PROCESS_CWDS;
mod net;
use net::*;
mod ipc;
use ipc::*;
mod shm;
use shm::*;
mod gui;
use gui::*;
mod device;
use device::*;
mod block;
use block::*;
mod registry;
use registry::*;
mod clipboard;
use clipboard::*;
mod netdev;
use netdev::*;
mod io;
use io::*;
mod fsd;
use fsd::*;
mod process;
use process::*;
mod persist;
mod fs;
use fs::*;
mod mem;
use mem::*;
mod terminal;
mod klog;
mod storage;
mod disks;
mod pipe;
use pipe::{sys_dup2, sys_pipe};
mod thread;
mod camera;
mod env;
pub use env::{entries_of as env_entries_of, inherit as env_inherit, set_block as env_set_block, set_default as env_set_default};
pub use terminal::term_capture_on_exit;
mod accounts;
mod hwinfo;
use accounts::*;

// ============================================================
// Syscall Statistics
// ============================================================

/// Syscall statistics
pub struct SyscallStats {
    /// Total syscall count
    pub total_calls: AtomicU64,
    /// Failed syscalls
    pub failed_calls: AtomicU64,
    /// Calls per syscall number
    pub per_syscall: [AtomicU64; 256],
}

impl SyscallStats {
    pub const fn new() -> Self {
        const ZERO: AtomicU64 = AtomicU64::new(0);
        SyscallStats {
            total_calls: AtomicU64::new(0),
            failed_calls: AtomicU64::new(0),
            per_syscall: [ZERO; 256],
        }
    }
    
    pub fn record(&self, syscall_num: u64, success: bool) {
        self.total_calls.fetch_add(1, Ordering::Relaxed);
        if !success {
            self.failed_calls.fetch_add(1, Ordering::Relaxed);
        }
        if syscall_num < 256 {
            self.per_syscall[syscall_num as usize].fetch_add(1, Ordering::Relaxed);
        }
    }
}

static SYSCALL_STATS: SyscallStats = SyscallStats::new();

/// Get syscall statistics
pub fn get_stats() -> (u64, u64) {
    (
        SYSCALL_STATS.total_calls.load(Ordering::Relaxed),
        SYSCALL_STATS.failed_calls.load(Ordering::Relaxed),
    )
}

/// Drop any outstanding FS-server RPC the dying process held (R2), so the single
/// request slot can't wedge if a caller exits mid-RPC.
pub fn fsd_release_process(pid: ProcessId) {
    fsd::release_process(pid);
    fs::release_exec_read(pid);
}

/// Mirror a received NIC frame to the user-space network daemon (R2 netd). Called
/// from the kernel NIC RX path; non-destructive (the kernel stack keeps the original).
pub fn netd_mirror_rx(frame: &[u8]) {
    netdev::mirror_rx(frame);
}

pub fn close_process_files(pid: ProcessId) {
    if let Some(table) = FD_TABLES.lock().remove(&pid) {
        // Reap any kernel sockets the dying process still had open.
        for slot in table.fds.iter() {
            if let Some(desc) = slot {
                if let Some(id) = desc.socket_id() {
                    crate::drivers::network::close_socket(id);
                }
            }
        }
    }
    PROCESS_CWDS.lock().remove(&pid);
    crate::drivers::framework::release_user_driver_pid(pid);
    // A dying camera client stops its stream now (not after the watchdog).
    if crate::drivers::usb::uvc::owner() == pid as u64 {
        crate::drivers::xhci::camera_stop();
    }
    crate::drivers::framework::revoke_io_grants(pid);
    block::release_async(pid);
    crate::kernel::registry::release_process(pid);
    crate::kernel::handles::release_process(pid);
    crate::servers::filesystem::flock_release_pid(pid);
    env::release(pid);
}

/// Number of processes that currently own an FD table (diagnostics: a repeated
/// spawn/exit loop should leave this flat once the cleanup path runs).
pub fn fd_table_count() -> usize {
    FD_TABLES.lock().len()
}

pub(super) fn fs_error_to_syscall(error: FsError) -> SyscallError {
    match error {
        FsError::NotFound => SyscallError::ENOENT,
        FsError::AlreadyExists => SyscallError::EEXIST,
        FsError::NotAFile => SyscallError::EISDIR,
        FsError::NotADirectory => SyscallError::ENOTDIR,
        FsError::DirectoryNotEmpty => SyscallError::ENOTEMPTY,
        FsError::PermissionDenied => SyscallError::EACCES,
        FsError::IoError => SyscallError::EIO,
        FsError::DeviceBusy => SyscallError::EBUSY,
        FsError::AlreadyMounted | FsError::NotMounted | FsError::DeviceNotFound => SyscallError::ENXIO,
    }
}

pub(super) fn fill_fixed(dst: &mut [u8], src: &[u8]) {
    let len = core::cmp::min(dst.len().saturating_sub(1), src.len());
    dst[..len].copy_from_slice(&src[..len]);
}

pub(super) fn fixed_to_string(src: &[u8]) -> String {
    let len = src.iter().position(|&b| b == 0).unwrap_or(src.len());
    String::from_utf8_lossy(&src[..len]).trim().into()
}


// ============================================================
// Syscall Handler
// ============================================================

/// Arguments for a syscall (up to 6 arguments like Linux)
#[derive(Debug, Clone, Copy)]
pub struct SyscallArgs {
    pub arg0: u64,
    pub arg1: u64,
    pub arg2: u64,
    pub arg3: u64,
    pub arg4: u64,
    pub arg5: u64,
}

/// Register frame captured from int 0x80 entry.
///
/// ABI convention used by MikroOS user code:
/// - rax: syscall number
/// - rdi, rsi, rdx, r10, r8, r9: up to 6 arguments
#[derive(Debug, Clone, Copy)]
pub struct SyscallRegisterFrame {
    pub syscall_num: u64,
    pub arg0: u64,
    pub arg1: u64,
    pub arg2: u64,
    pub arg3: u64,
    pub arg4: u64,
    pub arg5: u64,
}

/// Register save area built by `syscall_interrupt_stub`.
///
/// The first fields mirror the explicit pushes in the stub.  The trailing
/// interrupt-frame fields are pushed by the CPU for the Ring-3 -> Ring-0
/// transition and let the scheduler resume a yielding task at the instruction
/// after `int 0x80`.
#[repr(C)]
pub struct SyscallSavedRegisters {
    pub rax: u64,
    pub rbx: u64,
    pub rcx: u64,
    pub rdx: u64,
    pub rdi: u64,
    pub rsi: u64,
    pub rbp: u64,
    pub r8: u64,
    pub r9: u64,
    pub r10: u64,
    pub r11: u64,
    pub r12: u64,
    pub r13: u64,
    pub r14: u64,
    pub r15: u64,
    pub rip: u64,
    pub cs: u64,
    pub rflags: u64,
    pub user_rsp: u64,
    pub ss: u64,
}

/// Capture syscall ABI registers at interrupt entry.
#[cfg(target_arch = "x86_64")]
pub unsafe fn capture_syscall_registers() -> SyscallRegisterFrame {
    let mut rax: u64;
    let mut rdi: u64;
    let mut rsi: u64;
    let mut rdx: u64;
    let mut r10: u64;
    let mut r8: u64;
    let mut r9: u64;

    asm!(
        "mov {rax_out}, rax",
        "mov {rdi_out}, rdi",
        "mov {rsi_out}, rsi",
        "mov {rdx_out}, rdx",
        "mov {r10_out}, r10",
        "mov {r8_out}, r8",
        "mov {r9_out}, r9",
        rax_out = out(reg) rax,
        rdi_out = out(reg) rdi,
        rsi_out = out(reg) rsi,
        rdx_out = out(reg) rdx,
        r10_out = out(reg) r10,
        r8_out = out(reg) r8,
        r9_out = out(reg) r9,
        options(nostack, nomem, preserves_flags),
    );

    SyscallRegisterFrame {
        syscall_num: rax,
        arg0: rdi,
        arg1: rsi,
        arg2: rdx,
        arg3: r10,
        arg4: r8,
        arg5: r9,
    }
}

/// Write syscall return value back to rax for iret to userspace.
pub unsafe fn set_syscall_return_value(ret: i64) {
    asm!(
        "mov rax, {ret_in}",
        ret_in = in(reg) ret as u64,
        options(nostack, nomem, preserves_flags),
    );
}

/// Sentinel returned by a syscall handler that wants to be restarted after
/// yielding the CPU (cooperative blocking). No real syscall returns `i64::MIN`.
pub const SYS_RETRY: i64 = i64::MIN;

/// Sentinel returned by a handler that queued its caller on a wait queue
/// (`waitq::prepare`) and found the condition false: the gate rewinds the user
/// RIP and BLOCKS the task (no polling) until a waker or a timeout makes it
/// runnable; the syscall then re-executes. See `kernel::waitq`.
pub const SYS_BLOCK: i64 = i64::MIN + 1;

/// Rust half of the int 0x80 syscall gate.
///
/// The assembly stub passes a pointer to saved user GP registers before any
/// Rust code has a chance to clobber them.  The return value is written back to
/// saved `rax` by the stub before `iretq`.
#[cfg(target_arch = "x86_64")]
#[no_mangle]
pub extern "C" fn syscall_interrupt_entry(regs: *mut SyscallSavedRegisters) -> u64 {
    if regs.is_null() {
        return SyscallError::EFAULT as i64 as u64;
    }

    let regs = unsafe { &mut *regs };
    // Identify the caller by the ACTIVE address space (CR3), not the cooperative
    // `current_process`. The two can momentarily diverge under heavy load (the
    // scheduler updates `current_process` and CR3 at slightly different points),
    // and the syscall's copy-in/out (`copy_to_user`/`copy_from_user`) validates
    // against this pid's page tables but dereferences the LIVE CR3. If they
    // disagree, a syscall validates process A's range while reading/writing
    // process B's memory — silently corrupting another GUI process's heap (garbage
    // Vec/slice pointers → the compositor's memcpy-from-null and the terminal's
    // glyph-cache crashes under rapid input). Deriving identity from CR3 keeps the
    // validated address space and the one actually accessed the same process.
    //
    // Threads: CR3 names the PROCESS; the per-CPU scheduler slot names which of
    // its threads is running. Handlers get the process id (`pid` = tgid — every
    // fd/security/IPC table is per-process); thread-scoped state (saved context,
    // SYS_RETRY park, futex/join/sleep) uses `tid`.
    let (tid, pid) = super::usermode::current_user_tid().unwrap_or((0, 0));

    // A Ring-3 caller with no live task is a thread of a process that was just
    // killed from another CPU (its PCB is Terminated, this CPU's slot cleared)
    // but hasn't been switched off yet. Never run its syscall as "pid 0" —
    // drop it and dispatch something else.
    if tid == 0 && (regs.cs & 3) == 3 {
        let _ = super::scheduler::schedule();
        super::usermode::dispatch_current_scheduled();
        super::memory::switch_to_kernel_address_space();
        x86_64::instructions::interrupts::enable();
        loop {
            x86_64::instructions::hlt();
        }
    }

    if tid != 0 {
        // Save the COMPLETE register state, not just rip/rsp/rflags/cs/ss. The
        // saved snapshot is what the scheduler restores if this process is later
        // resumed via the full-context path (`resume_task`/`enter_task`). Saving
        // only 5 fields left the 15 GPRs stale from an earlier preemption, so a
        // resume reinstated garbage pointer registers → sporadic near-null write
        // faults under heavy syscall load (mouse movement + rendering). `regs`
        // already holds every GPR pushed by the syscall stub.
        let ctx = super::process::CpuContext {
            gpr: [
                regs.rax, regs.rbx, regs.rcx, regs.rdx, regs.rdi, regs.rsi, regs.rbp,
                regs.r8, regs.r9, regs.r10, regs.r11, regs.r12, regs.r13, regs.r14, regs.r15,
            ],
            rip: regs.rip,
            rsp: regs.user_rsp,
            rflags: regs.rflags,
            cs: regs.cs,
            ss: regs.ss,
        };
        super::process::PROCESS_MANAGER.lock().save_full_context(tid, ctx);
    }

    let (ret, exec) = syscall_common(
        tid,
        pid,
        regs.rax,
        SyscallArgs {
            arg0: regs.rdi,
            arg1: regs.rsi,
            arg2: regs.rdx,
            arg3: regs.r10,
            arg4: regs.r8,
            arg5: regs.r9,
        },
    );
    // In-place exec (SYS_EXECVE / SYS_EXEC): the handler swapped in a new image
    // and loaded its CR3; resume the NEW program at its entry with a clean
    // register file instead of returning into the (now unmapped) old one.
    if let Some((rip, rsp)) = exec {
        regs.rax = 0; regs.rbx = 0; regs.rcx = 0; regs.rdx = 0;
        regs.rdi = 0; regs.rsi = 0; regs.rbp = 0;
        regs.r8 = 0; regs.r9 = 0; regs.r10 = 0; regs.r11 = 0;
        regs.r12 = 0; regs.r13 = 0; regs.r14 = 0; regs.r15 = 0;
        regs.rip = rip;
        regs.user_rsp = rsp;
        regs.rflags = 0x202;
    }
    ret
}

/// aarch64 half of the syscall gate (`svc #0` from EL0, dispatched by
/// `arm64::exceptions`): number in x8, arguments in x0..x5, result in x0.
/// The full register file is saved first for the same reasons as on x86.
#[cfg(target_arch = "aarch64")]
pub fn svc_entry(frame: &mut crate::arm64::exceptions::TrapFrame) {
    let (tid, pid) = super::usermode::current_user_tid().unwrap_or((0, 0));
    if tid == 0 {
        // See the x86 entry: a thread of a just-killed process.
        let _ = super::scheduler::schedule();
        super::usermode::dispatch_current_scheduled();
        super::memory::switch_to_kernel_address_space();
        x86_64::instructions::interrupts::enable();
        loop {
            x86_64::instructions::hlt();
        }
    }
    super::process::PROCESS_MANAGER.lock().save_full_context(tid, frame.to_context());
    let x = frame.x;
    let (ret, exec) = syscall_common(
        tid,
        pid,
        x[8],
        SyscallArgs { arg0: x[0], arg1: x[1], arg2: x[2], arg3: x[3], arg4: x[4], arg5: x[5] },
    );
    if let Some((pc, sp)) = exec {
        frame.x = [0; 31];
        frame.elr = pc;
        frame.sp_el0 = sp;
        frame.spsr = 0;
    }
    frame.x[0] = ret;
}

/// The architecture-neutral body of a syscall trap, run after the entry has
/// identified the caller and saved its full register snapshot. Returns the
/// result for the return register and, after an in-place exec, the new
/// program's (entry, stack) to resume at instead. Never returns when the
/// call blocks/retries or ended the calling task.
fn syscall_common(tid: ProcessId, pid: ProcessId, num: u64, args: SyscallArgs) -> (u64, Option<(u64, u64)>) {
    // Record whose syscall this CPU is running so in-kernel services that are
    // called without a pid (the VFS permission checks) judge THIS process's
    // credentials, not the global login session. Syscalls run to completion on
    // their CPU (blocking ones rewind and retry), so the slot can't be
    // clobbered mid-call by another process.
    set_acting_pid(pid);
    thread::set_acting_tid(tid);
    let ret = syscall_handler(pid, num, args);
    set_acting_pid(0);
    thread::set_acting_tid(0);

    let exec = if tid != 0 { env::take_exec_resume(tid) } else { None };

    // Restartable (cooperative blocking) syscall. The handler can't complete yet
    // (e.g. waiting for a network reply). Spinning here would freeze the WHOLE
    // system — the kernel can't preempt a process inside a syscall. Instead rewind
    // the user RIP so `int 0x80` re-executes, sleep this process one tick, and let
    // every other process run. When it's scheduled again the syscall re-runs and
    // re-checks its condition. To userspace it looks like an ordinary blocking
    // call, but the rest of the system stays live the whole time.
    if tid != 0 && ret == SYS_BLOCK {
        {
            let mut pm = super::process::PROCESS_MANAGER.lock();
            if let Some(p) = pm.get_process_mut(tid) {
                p.cpu_context.rip = p.cpu_context.rip.wrapping_sub(SYSCALL_INSN_LEN);
            }
        }
        // Blocked: the task leaves this CPU until woken. Not blocked (a wake
        // raced in after `prepare`): `schedule()` requeues it and the rewound
        // syscall simply re-runs.
        let _ = crate::kernel::waitq::commit_restart(tid);
        let _ = super::scheduler::schedule();
        super::usermode::dispatch_current_scheduled();
        super::memory::switch_to_kernel_address_space();
        x86_64::instructions::interrupts::enable();
        loop {
            x86_64::instructions::hlt();
        }
    }
    if tid != 0 && ret == SYS_RETRY {
        {
            let mut pm = super::process::PROCESS_MANAGER.lock();
            if let Some(p) = pm.get_process_mut(tid) {
                // `int 0x80` is 2 bytes; the saved RIP points just past it.
                p.cpu_context.rip = p.cpu_context.rip.wrapping_sub(SYSCALL_INSN_LEN);
            }
        }
        let now = super::interrupts::get_ticks();
        thread::retry_park(tid, now);
        let _ = super::scheduler::schedule();
        super::usermode::dispatch_current_scheduled();
        // Nothing else was ready → idle until the timer wakes us to retry.
        super::memory::switch_to_kernel_address_space();
        x86_64::instructions::interrupts::enable();
        loop {
            x86_64::instructions::hlt();
        }
    }

    // Sync the entry-time full-context snapshot's `rax` (which holds the syscall
    // NUMBER) with the value the stub will iret with. Otherwise a later resume via
    // the full-context path — e.g. when a child exits and the scheduler
    // re-dispatches this process instead of returning through the syscall stub —
    // restores `rax` = syscall number, so the call appears to "return" its own
    // number. This is what made `msgrecv` (#82) hand back 82 and the GUI terminal
    // panic on `buf[..82]`. The RETRY path above never reaches here (it rewinds RIP
    // to re-run the call, which correctly needs `rax` = the number).
    //
    // Only while the task is still this CPU's current one: a handler that took
    // its caller off the CPU (sleep, yield, futex wait, exit) has already
    // committed the return value itself (`thread::commit_return`) BEFORE the task
    // became runnable elsewhere — writing it here could land after another CPU
    // resumed the task and it entered its NEXT syscall, clobbering that snapshot.
    let still_current = {
        let sched = super::scheduler::SCHEDULER.lock();
        sched.current_tid().map(|t| t == tid).unwrap_or(false)
    };
    if tid != 0 && still_current {
        super::process::PROCESS_MANAGER.lock().set_saved_rax(tid, ret as u64);
    }

    // Re-spawn any service whose restart was queued during a crash teardown (most
    // importantly the compositor). This is the ONLY place restarts get driven on a
    // running GUI system — without it a crashed compositor's restart sits queued
    // forever (nothing else calls `process_pending_restarts`) and the desktop
    // freezes permanently. Safe here: the handler has returned (no locks held) and
    // this is a normal kernel context, not the timer ISR. Cheap when idle (one
    // atomic load); the surviving services `sleep` every tick, so a downed
    // compositor is rebuilt within ~1 tick.
    crate::kernel::serviced::drive_pending_restarts();
    // Service manager housekeeping (dependency-ordered starts, readiness
    // timeouts, watchdogs, delayed restarts) and the polled serial console:
    // both rate-limited to once per timer tick, one atomic load otherwise.
    crate::kernel::serviced::drive();
    crate::drivers::serial::drive_console();
    // Escalate unacknowledged SIGTERMs to kills once their grace period ends
    // (one atomic load when nothing is due; see scheduler::drive_signal_escalations).
    super::scheduler::drive_signal_escalations();
    // Opt-in SMP stress harness (MIKRO_SMP_STRESS build only; one branch otherwise).
    super::smp::drive_stress_test();

    // If the syscall terminated the current process, do not return to its
    // userspace frame.  Pick another runnable task or restore the shell.
    let process_alive = {
        let sched = super::scheduler::SCHEDULER.lock();
        sched.current_tid().map(|t| t == tid).unwrap_or(false)
    };
    if !process_alive {
        super::usermode::dispatch_current_scheduled();
        super::memory::switch_to_kernel_address_space();
        // crate::serial_println!("[syscall] process exited — restarting shell");
        crate::shell::start();
        x86_64::instructions::interrupts::enable();
        loop {
            x86_64::instructions::hlt();
        }
    }

    (ret as u64, exec)
}

impl SyscallArgs {
    pub const fn new() -> Self {
        SyscallArgs {
            arg0: 0,
            arg1: 0,
            arg2: 0,
            arg3: 0,
            arg4: 0,
            arg5: 0,
        }
    }
}

/// Main syscall dispatcher
/// Length of the trapping instruction a restarted syscall rewinds over
/// (`int 0x80` / `svc #0`).
#[cfg(target_arch = "x86_64")]
pub(crate) const SYSCALL_INSN_LEN: u64 = 2;
#[cfg(target_arch = "aarch64")]
pub(crate) const SYSCALL_INSN_LEN: u64 = 4;

pub fn syscall_handler(pid: ProcessId, syscall_num: u64, args: SyscallArgs) -> i64 {
    let syscall = SyscallNumber::from_u64(syscall_num);

    // Enforce a sandboxed process's CPU-time budget at each syscall boundary.
    // Exit is always allowed through so an over-budget process can still die
    // cleanly. For unsandboxed processes (incl. pid 0) this is a no-op.
    if syscall != SyscallNumber::Exit && !crate::kernel::sandbox::check_cpu_limit(pid) {
        crate::serial_println!("[sandbox] pid={} killed: CPU budget exceeded", pid);
        super::scheduler::terminate_process_with_exit(pid, -9);
        let _ = super::scheduler::schedule();
        return SyscallError::EINTR as i64;
    }

    // Enforce the process's seccomp filter (if one is installed) before dispatch.
    // `Exit` is always permitted so a filtered process can still die cleanly. A
    // `Kill` action terminates the process inside `check`; a `Deny` just blocks —
    // either way a blocked call returns EPERM and never reaches the handler.
    // Processes without a filter (the default, incl. all GUI apps) are unaffected.
    if syscall != SyscallNumber::Exit && !crate::kernel::seccomp::check(pid, syscall_num) {
        crate::kernel::audit::record(
            pid,
            crate::kernel::audit::AuditEvent::SeccompDenied(syscall_num),
        );
        return SyscallError::EPERM as i64;
    }

    let result = match syscall {
        // Process management
        SyscallNumber::Exit => sys_exit(pid, args.arg0 as i32),
        SyscallNumber::Fork => sys_fork(pid),
        SyscallNumber::Wait => sys_wait(pid, args.arg0),
        SyscallNumber::GetPid => sys_getpid(pid),
        SyscallNumber::GetPPid => sys_getppid(pid),
        SyscallNumber::Yield => sys_yield(pid),
        SyscallNumber::Sleep => sys_sleep(pid, args.arg0),
        SyscallNumber::Kill => sys_kill(pid, args.arg0, args.arg1 as i32),
        SyscallNumber::Spawn => sys_spawn(pid, args.arg0, args.arg1),
        
        // File operations
        SyscallNumber::Open => sys_open(pid, args.arg0, args.arg1 as i32),
        SyscallNumber::Close => sys_close(pid, args.arg0 as i32),
        SyscallNumber::Read => sys_read(pid, args.arg0 as i32, args.arg1, args.arg2),
        SyscallNumber::Write => sys_write(pid, args.arg0 as i32, args.arg1, args.arg2),
        SyscallNumber::Seek => sys_seek(pid, args.arg0 as i32, args.arg1 as i64, args.arg2 as i32),
        SyscallNumber::Stat => sys_stat(pid, args.arg0, args.arg1),
        SyscallNumber::Fstat => sys_fstat(pid, args.arg0 as i32, args.arg1),
        SyscallNumber::Mkdir => sys_mkdir(pid, args.arg0, args.arg1 as u32),
        SyscallNumber::Rmdir => sys_rmdir(pid, args.arg0),
        SyscallNumber::Unlink => sys_unlink(pid, args.arg0),
        SyscallNumber::Readdir => sys_readdir(pid, args.arg0, args.arg1, args.arg2),
        SyscallNumber::Chdir => sys_chdir(pid, args.arg0),
        SyscallNumber::Getcwd => sys_getcwd(pid, args.arg0, args.arg1),
        SyscallNumber::Chmod => sys_chmod(pid, args.arg0, args.arg1 as u32),
        SyscallNumber::Chown => sys_chown(pid, args.arg0, args.arg1 as u32, args.arg2 as u32),
        SyscallNumber::Rename => sys_rename(pid, args.arg0, args.arg1),
        SyscallNumber::StatFs => sys_statfs(pid, args.arg0),
        SyscallNumber::Fsync => sys_fsync(pid, args.arg0 as i32),
        SyscallNumber::Symlink => sys_symlink(pid, args.arg0, args.arg1, args.arg2, args.arg3),
        SyscallNumber::Readlink => sys_readlink(pid, args.arg0, args.arg1, args.arg2),
        SyscallNumber::Link => sys_link(pid, args.arg0, args.arg1, args.arg2, args.arg3),
        
        // Memory management
        SyscallNumber::Brk => sys_brk(pid, args.arg0),
        SyscallNumber::Mmap => sys_mmap(pid, args.arg0, args.arg1, args.arg2, args.arg3, args.arg4, args.arg5),
        SyscallNumber::Munmap => sys_munmap(pid, args.arg0, args.arg1),
        SyscallNumber::Mprotect => sys_mprotect(pid, args.arg0, args.arg1, args.arg2),
        SyscallNumber::Msync => sys_msync(pid, args.arg0, args.arg1, args.arg2),
        SyscallNumber::SetRlimit => sys_setrlimit(pid, args.arg0, args.arg1),
        SyscallNumber::GetRlimit => sys_getrlimit(pid, args.arg0, args.arg1),
        SyscallNumber::MemInfo => sys_meminfo(pid, args.arg0),
        SyscallNumber::ProcMemInfo => sys_proc_meminfo(pid, args.arg0, args.arg1),
        SyscallNumber::Madvise => sys_madvise(pid, args.arg0, args.arg1, args.arg2),

        // Time
        SyscallNumber::GetTime => sys_gettime(),
        SyscallNumber::SetTime => sys_settime(pid, args.arg0),
        SyscallNumber::NanoSleep => sys_nanosleep(pid, args.arg0, args.arg1),

        // System info
        SyscallNumber::Uname => sys_uname(pid, args.arg0),
        SyscallNumber::Sysinfo => sys_sysinfo(pid, args.arg0),
        SyscallNumber::GetUid => sys_getuid(pid),
        SyscallNumber::GetGid => sys_getgid(pid),
        SyscallNumber::SetUid => sys_setuid(pid, args.arg0 as u32),
        SyscallNumber::SetGid => sys_setgid(pid, args.arg0 as u32),
        SyscallNumber::ProcInfo => sys_procinfo(pid, args.arg0, args.arg1),

        // IPC (message passing)
        SyscallNumber::MsgSend => sys_msgsend(pid, args.arg0, args.arg1, args.arg2),
        SyscallNumber::MsgRecv => sys_msgrecv(pid, args.arg0, args.arg1, args.arg2),
        SyscallNumber::MsgRecvTimeout => {
            sys_msgrecv_timeout(pid, args.arg0, args.arg1, args.arg2, args.arg3)
        }

        // Shared memory (window-server surfaces)
        SyscallNumber::ShmCreate => sys_shm_create(pid, args.arg0),
        SyscallNumber::ShmAttach => sys_shm_attach(pid, args.arg0, args.arg1, args.arg2),
        SyscallNumber::ShmDetach => sys_shm_detach(pid, args.arg0),

        // BSD sockets
        SyscallNumber::Socket => sys_socket(pid, args.arg0, args.arg1, args.arg2),
        SyscallNumber::Bind => sys_bind(pid, args.arg0 as i32, args.arg1, args.arg2),
        SyscallNumber::Connect => sys_connect(pid, args.arg0 as i32, args.arg1, args.arg2),
        SyscallNumber::Send => sys_send(pid, args.arg0 as i32, args.arg1, args.arg2),
        SyscallNumber::Recv => sys_recv(pid, args.arg0 as i32, args.arg1, args.arg2),
        SyscallNumber::Listen => sys_listen(pid, args.arg0 as i32, args.arg1),
        SyscallNumber::Accept => sys_accept(pid, args.arg0 as i32, args.arg1, args.arg2),

        // Networking
        SyscallNumber::NetPing => sys_net_ping(pid, args.arg0, args.arg1, args.arg2),
        SyscallNumber::NetResolve => sys_net_resolve(pid, args.arg0),
        SyscallNumber::NetIfaces => sys_net_ifaces(pid, args.arg0, args.arg1),
        SyscallNumber::NetArp => sys_net_arp(pid, args.arg0, args.arg1),
        SyscallNumber::NetRoutes => sys_net_routes(pid, args.arg0, args.arg1),
        SyscallNumber::NetIfctl => sys_net_ifctl(pid, args.arg0, args.arg1),
        SyscallNumber::GetRandom => sys_getrandom(pid, args.arg0, args.arg1, args.arg2),
        SyscallNumber::NetFirewall => sys_net_firewall(pid, args.arg0, args.arg1, args.arg2),
        SyscallNumber::NtpSync => sys_ntp_sync(pid, args.arg0, args.arg1),
        SyscallNumber::SockAddrOp => sys_sock_addr(pid, args.arg0 as i32, args.arg1, args.arg2),
        SyscallNumber::SockCtl => sys_sock_ctl(pid, args.arg0 as i32, args.arg1, args.arg2),
        SyscallNumber::NetResolveAddr => sys_net_resolve_addr(pid, args.arg0, args.arg1, args.arg2),
        SyscallNumber::NetPing6 => sys_net_ping6(pid, args.arg0, args.arg1, args.arg2),
        SyscallNumber::NetSockets => sys_net_sockets(pid, args.arg0, args.arg1),
        SyscallNumber::NetAddrs6 => sys_net_addrs6(pid, args.arg0, args.arg1),
        SyscallNumber::SockSendTo => {
            sys_sock_sendto(pid, args.arg0 as i32, args.arg1, args.arg2, args.arg3, args.arg4, args.arg5)
        }
        SyscallNumber::SockRecvFrom => {
            sys_sock_recvfrom(pid, args.arg0 as i32, args.arg1, args.arg2, args.arg3, args.arg4, args.arg5)
        }
        SyscallNumber::SockOpt => sys_sock_opt(pid, args.arg0 as i32, args.arg1, args.arg2, args.arg3, args.arg4),
        SyscallNumber::Poll => sys_poll(pid, args.arg0, args.arg1, args.arg2),
        SyscallNumber::SockUnix => sys_sock_unix(pid, args.arg0 as i32, args.arg1, args.arg2, args.arg3),
        SyscallNumber::NetStats => sys_net_stats(pid, args.arg0, args.arg1, args.arg2),
        SyscallNumber::GuestLogin => sys_guest_login(pid),
        SyscallNumber::GuestWipe => sys_guest_wipe(pid),

        // Graphics / framebuffer
        SyscallNumber::FbInfo => sys_fb_info(pid, args.arg0),
        SyscallNumber::FbFill => sys_fb_fill(pid, args.arg0, args.arg1, args.arg2, args.arg3, args.arg4),
        SyscallNumber::FbBlit => sys_fb_blit(pid, args.arg0, args.arg1, args.arg2, args.arg3, args.arg4),
        SyscallNumber::FbPresent => sys_fb_present(pid, args.arg0, args.arg1, args.arg2, args.arg3, args.arg4),
        SyscallNumber::KbdPoll => sys_kbd_poll(pid, args.arg0, args.arg1),
        SyscallNumber::FbMap => sys_fb_map(pid, args.arg0),
        SyscallNumber::FbFlush => sys_fb_flush(pid, args.arg0, args.arg1, args.arg2, args.arg3),
        SyscallNumber::BatteryInfo => sys_battery_info(pid, args.arg0),
        SyscallNumber::DisplayModes => sys_display_modes(pid, args.arg0, args.arg1),
        SyscallNumber::DisplaySetMode => sys_display_set_mode(pid, args.arg0, args.arg1),
        // USB camera (330-333)
        SyscallNumber::CameraInfo => camera::sys_camera_info(pid, args.arg0),
        SyscallNumber::CameraStart => camera::sys_camera_start(pid),
        SyscallNumber::CameraFrame => camera::sys_camera_frame(pid, args.arg0, args.arg1, args.arg2),
        SyscallNumber::CameraStop => camera::sys_camera_stop(pid),
        // User accounts (320-324)
        SyscallNumber::UserCreate => sys_user_create(pid, args.arg0, args.arg1, args.arg2, args.arg3, args.arg4),
        SyscallNumber::UserDelete => sys_user_delete(pid, args.arg0, args.arg1),
        SyscallNumber::UserSetAvatar => sys_user_set_avatar(pid, args.arg0, args.arg1, args.arg2, args.arg3),
        SyscallNumber::UserGetAvatar => sys_user_get_avatar(pid, args.arg0, args.arg1, args.arg2, args.arg3),
        SyscallNumber::UserList => sys_user_list(pid, args.arg0, args.arg1),
        // Hardware / system information (syscall/hwinfo.rs)
        SyscallNumber::HwCpu => hwinfo::sys_hw_cpu(pid, args.arg0),
        SyscallNumber::HwPci => hwinfo::sys_hw_pci(pid, args.arg0, args.arg1),
        SyscallNumber::HwUsb => hwinfo::sys_hw_usb(pid, args.arg0, args.arg1),
        SyscallNumber::HwFirmware => hwinfo::sys_hw_firmware(pid, args.arg0),
        SyscallNumber::HwKernel => hwinfo::sys_hw_kernel(pid, args.arg0),
        SyscallNumber::HwDevices => hwinfo::sys_hw_devices(pid, args.arg0),
        SyscallNumber::HwNet => hwinfo::sys_hw_net(pid, args.arg0, args.arg1),
        SyscallNumber::AudioPlay => sys_audio_play(pid, args.arg0, args.arg1),
        SyscallNumber::AudioVolume => sys_audio_volume(pid, args.arg0),
        SyscallNumber::MouseSetSpeed => sys_mouse_set_speed(pid, args.arg0),
        SyscallNumber::KbdSetTypematic => sys_kbd_set_typematic(pid, args.arg0, args.arg1),
        SyscallNumber::MouseSetButtons => sys_mouse_set_buttons(pid, args.arg0, args.arg1),
        SyscallNumber::MouseSetScroll => sys_mouse_set_scroll(pid, args.arg0, args.arg1),
        SyscallNumber::SetInitialPassword => sys_set_initial_password(pid, args.arg0, args.arg1, args.arg2, args.arg3),
        SyscallNumber::Logout => sys_logout(pid),
        SyscallNumber::MsgCall => sys_msg_call(pid, args.arg0, args.arg1, args.arg2, args.arg3, args.arg4, args.arg5),
        SyscallNumber::MsgReply => sys_msg_reply(pid, args.arg0, args.arg1, args.arg2, args.arg3),
        SyscallNumber::SigPending => sys_sig_pending(pid),
        SyscallNumber::SetPgid => sys_setpgid(pid, args.arg0, args.arg1),
        SyscallNumber::KbdEvents => sys_kbd_events(pid, args.arg0, args.arg1),
        SyscallNumber::KbdSetLayout => sys_kbd_set_layout(pid, args.arg0),
        SyscallNumber::KbdGetLayout => sys_kbd_get_layout(pid),
        SyscallNumber::PipeNew => sys_pipe(pid, args.arg0),
        SyscallNumber::Dup2 => sys_dup2(pid, args.arg0 as i32, args.arg1 as i32),
        SyscallNumber::TermSpawnEx => sys_term_spawn_ex(pid, args.arg0, args.arg1, args.arg2),
        SyscallNumber::ShellExec => sys_shell_exec(pid, args.arg0, args.arg1, args.arg2, args.arg3),
        SyscallNumber::TermSpawn => sys_term_spawn(pid, args.arg0, args.arg1),
        SyscallNumber::TermPoll => sys_term_poll(pid, args.arg0, args.arg1, args.arg2, args.arg3),
        SyscallNumber::TermInput => sys_term_input(pid, args.arg0, args.arg1, args.arg2),
        SyscallNumber::MemCommit => sys_mem_commit(pid, args.arg0, args.arg1),
        SyscallNumber::ShellInteractive => sys_shell_interactive(pid),
        SyscallNumber::ShellKey => sys_shell_key(pid, args.arg0, args.arg1, args.arg2),
        SyscallNumber::InputPoll => sys_input_poll(pid, args.arg0),

        // Authentication
        SyscallNumber::Login => sys_login(pid, args.arg0, args.arg1, args.arg2, args.arg3),
        SyscallNumber::SessionInfo => sys_session_info(pid, args.arg0),
        SyscallNumber::ListUsers => sys_list_users(pid, args.arg0, args.arg1),
        SyscallNumber::Power => sys_power(pid, args.arg0),
        SyscallNumber::BootInfo => sys_boot_info(pid, args.arg0, args.arg1),
        SyscallNumber::AcpiInfo => sys_acpi_info(pid, args.arg0, args.arg1),
        SyscallNumber::SvcList => sys_svc_list(pid, args.arg0, args.arg1),
        SyscallNumber::SvcCtl => sys_svc_ctl(pid, args.arg0, args.arg1, args.arg2),

        // Device / driver control
        SyscallNumber::Ioctl => sys_ioctl(pid, args.arg0, args.arg1, args.arg2),
        SyscallNumber::BlkInfo => sys_blk_info(pid),
        SyscallNumber::BlkRead => sys_blk_read(pid, args.arg0, args.arg1, args.arg2),
        SyscallNumber::BlkWrite => sys_blk_write(pid, args.arg0, args.arg1, args.arg2),
        SyscallNumber::FsNextReq => sys_fs_next_request(pid, args.arg0, args.arg1),
        SyscallNumber::FsReply => sys_fs_reply(pid, args.arg0 as i64, args.arg1, args.arg2),
        SyscallNumber::Flock => sys_flock(pid, args.arg0, args.arg1 as i32),
        SyscallNumber::FsReady => sys_fs_ready(pid, args.arg0),
        SyscallNumber::NetDevInfo => sys_net_dev_info(pid, args.arg0, args.arg1),
        SyscallNumber::NetTx => sys_net_tx(pid, args.arg0, args.arg1),
        SyscallNumber::NetRx => sys_net_rx(pid, args.arg0, args.arg1),
        SyscallNumber::IoIn => sys_io_in(pid, args.arg0, args.arg1),
        SyscallNumber::IoOut => sys_io_out(pid, args.arg0, args.arg1, args.arg2),
        SyscallNumber::IrqSubscribe => sys_irq_subscribe(pid, args.arg0),
        SyscallNumber::IrqWait => sys_irq_wait(pid, args.arg0, args.arg1),
        SyscallNumber::NetInject => sys_net_inject(pid, args.arg0, args.arg1),
        SyscallNumber::NetOwnRx => sys_net_own_rx(pid),
        SyscallNumber::IoGrant => sys_io_grant(pid, args.arg0, args.arg1),
        SyscallNumber::MmioMap => sys_mmio_map(pid, args.arg0, args.arg1),
        SyscallNumber::BlkSubmit => sys_blk_submit(pid, args.arg0),
        SyscallNumber::BlkReap => sys_blk_reap(pid, args.arg0),
        SyscallNumber::SvcRegister => sys_svc_register(pid, args.arg0, args.arg1),
        SyscallNumber::SvcLookup => sys_svc_lookup(pid, args.arg0, args.arg1),
        SyscallNumber::VdsoBase => sys_vdso_base(pid),
        SyscallNumber::ClipSet => sys_clip_set(pid, args.arg0, args.arg1),
        SyscallNumber::ClipGet => sys_clip_get(pid, args.arg0, args.arg1),
        SyscallNumber::ClipHist => sys_clip_hist(pid, args.arg0, args.arg1, args.arg2),
        SyscallNumber::ClipSetImage => sys_clip_set_image(pid, args.arg0, args.arg1),
        SyscallNumber::ClipGetImage => sys_clip_get_image(pid, args.arg0, args.arg1),
        SyscallNumber::ClipInfo => sys_clip_info(pid, args.arg0),
        SyscallNumber::SvcLookupH => sys_svc_lookup_h(pid, args.arg0, args.arg1),
        SyscallNumber::MsgSendH => sys_msg_send_h(pid, args.arg0, args.arg1, args.arg2),
        SyscallNumber::HandleGrant => sys_handle_grant(pid, args.arg0, args.arg1),
        SyscallNumber::HandleForShm => sys_handle_for_shm(pid, args.arg0),
        SyscallNumber::HandleClose => sys_handle_close(pid, args.arg0),

        // Threads + futexes (syscall/thread.rs)
        SyscallNumber::ThreadCreate => thread::sys_thread_create(pid, args.arg0, args.arg1, args.arg2),
        SyscallNumber::ThreadExit => thread::sys_thread_exit(pid, args.arg0 as i32),
        SyscallNumber::ThreadJoin => thread::sys_thread_join(pid, args.arg0),
        SyscallNumber::GetTid => thread::sys_gettid(pid),
        SyscallNumber::ThreadSetFsBase => thread::sys_thread_set_fs_base(pid, args.arg0),
        SyscallNumber::FutexWait => thread::sys_futex_wait(pid, args.arg0, args.arg1, args.arg2, args.arg3),
        SyscallNumber::FutexWake => thread::sys_futex_wake(pid, args.arg0, args.arg1),
        SyscallNumber::SchedSetAffinity => thread::sys_sched_setaffinity(pid, args.arg0, args.arg1),
        // Priorities, monotonic clock, scheduler stats (syscall/thread.rs)
        SyscallNumber::SetPriority => thread::sys_setpriority(pid, args.arg0, args.arg1, args.arg2),
        SyscallNumber::GetPriority => thread::sys_getpriority(pid, args.arg0, args.arg1),
        SyscallNumber::ClockNs => thread::sys_clock_ns(),
        SyscallNumber::SchedStats => thread::sys_sched_stats(pid, args.arg0, args.arg1),

        // Exec
        SyscallNumber::Exec => sys_exec(pid, args.arg0, args.arg1, args.arg2),
        SyscallNumber::EnvGet => env::sys_env_get(pid, args.arg0, args.arg1),
        SyscallNumber::EnvSet => env::sys_env_set(pid, args.arg0, args.arg1),
        SyscallNumber::Execve => env::sys_execve(pid, args.arg0, args.arg1, args.arg2, args.arg3),
        SyscallNumber::SpawnEx => env::sys_spawn_ex(pid, args.arg0, args.arg1, args.arg2, args.arg3),
        SyscallNumber::SvcNotify => env::sys_svc_notify(pid, args.arg0),
        SyscallNumber::FdCloexec => env::sys_fd_cloexec(pid, args.arg0, args.arg1),

        // Debug
        SyscallNumber::DebugPrint => sys_debug_print(pid, args.arg0, args.arg1),
        SyscallNumber::KlogRead => klog::sys_klog_read(pid, args.arg0, args.arg1, args.arg2),
        SyscallNumber::BlkList => storage::sys_blk_list(pid, args.arg0, args.arg1),
        SyscallNumber::VolMount => storage::sys_vol_mount(pid, args.arg0, args.arg1),
        SyscallNumber::VolUmount => storage::sys_vol_umount(pid, args.arg0),
        SyscallNumber::FlockFd => storage::sys_flock_fd(pid, args.arg0 as i32, args.arg1),
        SyscallNumber::DiskList => disks::sys_disk_list(pid, args.arg0, args.arg1),
        SyscallNumber::DiskMount => disks::sys_disk_mount(pid, args.arg0),
        SyscallNumber::DiskUnmount => disks::sys_disk_unmount(pid, args.arg0),
        SyscallNumber::DiskFormat => disks::sys_disk_format(pid, args.arg0, args.arg1, args.arg2),
        SyscallNumber::DiskPartition => disks::sys_disk_partition(pid, args.arg0, args.arg1, args.arg2),
        SyscallNumber::DiskJob => disks::sys_disk_job(pid, args.arg0),
        SyscallNumber::DiskDataUsage => disks::sys_disk_data_usage(pid, args.arg0),
        
        // Not implemented
        _ => Err(SyscallError::ENOSYS),
    };
    
    let (ret_val, success) = match result {
        Ok(v) => (v, true),
        Err(e) => (e as i64, false),
    };
    
    SYSCALL_STATS.record(syscall_num, success);
    
    ret_val
}

// ============================================================
// Individual Syscall Implementations
// ============================================================

/// Enforce a process's sandbox filesystem-namespace policy for `path`.
/// A no-op for unsandboxed processes (the common case), so this is safe to call
/// on every path-accepting syscall. Returns EACCES when the sandbox forbids it.
pub(super) fn sandbox_check(pid: ProcessId, path: &str, write: bool) -> Result<(), SyscallError> {
    if crate::kernel::sandbox::check_path(pid, path, write) {
        Ok(())
    } else {
        crate::serial_println!(
            "[sandbox] DENY pid={} {} {}",
            pid,
            if write { "write" } else { "read" },
            path
        );
        Err(SyscallError::EACCES)
    }
}

/// Owner uid of a process, or the `nobody` sentinel (`u32::MAX`) when the process
/// has no security context. This MUST fail closed: returning 0 (root) on a missing
/// context is fail-OPEN — it would let a context-less pid pass every `uid == 0`
/// root gate (IPC "root sends anywhere", `sys_kill` cross-user, `settime`) and make
/// same-user checks spuriously match. `u32::MAX` is a real uid no process holds, so
/// it grants nothing and never collides with a legitimate owner.
/// Per-CPU (indexed by local APIC id) pid of the process whose syscall is
/// executing there; 0 = none (boot / kernel-shell context).
static ACTING_PID: [core::sync::atomic::AtomicU64; 256] =
    [const { core::sync::atomic::AtomicU64::new(0) }; 256];

fn set_acting_pid(pid: ProcessId) {
    let cpu = crate::kernel::smp::current_cpu_id() as usize & 0xFF;
    ACTING_PID[cpu].store(pid, core::sync::atomic::Ordering::Relaxed);
}

/// The process whose syscall is running on this CPU, if any. Kernel-internal
/// callers (boot, the kernel shell) see `None`.
pub fn acting_pid() -> Option<ProcessId> {
    let cpu = crate::kernel::smp::current_cpu_id() as usize & 0xFF;
    match ACTING_PID[cpu].load(core::sync::atomic::Ordering::Relaxed) {
        0 => None,
        pid => Some(pid),
    }
}

/// Run `f` with no acting process on this CPU, so VFS permission checks use
/// the kernel's own identity. For kernel-owned bookkeeping performed *during*
/// some process's syscall (e.g. the boot-counter file written when the
/// compositor's "display" registration marks the boot healthy), which must not
/// be judged as that process.
pub fn as_kernel<R>(f: impl FnOnce() -> R) -> R {
    let cpu = crate::kernel::smp::current_cpu_id() as usize & 0xFF;
    let prev = ACTING_PID[cpu].swap(0, core::sync::atomic::Ordering::Relaxed);
    let r = f();
    ACTING_PID[cpu].store(prev, core::sync::atomic::Ordering::Relaxed);
    r
}

fn process_uid(pid: ProcessId) -> u32 {
    SECURITY.read().get_context(pid).map(|c| c.uid as u32).unwrap_or(u32::MAX)
}


// ============================================================
// Initialization
// ============================================================

/// Initialize syscall subsystem
pub fn init() {
    // For x86_64, we could set up the SYSCALL/SYSRET MSRs here
    // For now, we use interrupt-based syscalls
    crate::serial_println!("[syscall] Syscall interface initialized");
}

#[cfg(feature = "test_mode")]
mod tests;
#[cfg(feature = "test_mode")]
pub use tests::TESTS;


