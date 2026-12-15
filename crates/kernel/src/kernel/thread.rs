//! Threads - MikroOS
//!
//! # Design: threads are PCBs that share a thread-group leader
//!
//! The scheduler's unit of execution is the PCB in `process::PROCESS_MANAGER`.
//! Rather than introduce a second schedulable type (which would have touched
//! every scheduler, timer, fault and syscall path), a Ring-3 thread is simply
//! another PCB whose `tgid` names its process's leader (the main thread, whose
//! `pid == tgid`). This is the Linux "task + thread group" model and the least
//! invasive correct option here:
//!
//! * **Shared address space** — a thread's PCB carries the leader's PML4 in
//!   `page_table_phys`, so the CR3 switch on dispatch is unchanged. Only the
//!   leader is entered in the CR3→pid index, so "who owns this address space"
//!   (faults, `copy_*_user` validation, demand paging, VMA lookups) still
//!   resolves to the process.
//! * **Shared fd table / security context / handles / IPC mailbox / cwd / …** —
//!   all of those are keyed by pid, and the syscall entry passes every handler
//!   the *tgid*. Thread-specific syscalls (gettid, thread_exit, futex, sleep,
//!   the SYS_RETRY park) use the per-CPU acting tid instead.
//! * **Per-thread state** — the register context (`cpu_context`), FS base
//!   (`fs_base`, IA32_FS_BASE for TLS), FPU/SSE/AVX area (`fpu.rs`, switched
//!   eagerly), CPU affinity mask and futex/join wait state live in the thread's
//!   own PCB.
//! * **Kernel stacks are per-CPU, not per-thread.** Kernel code never blocks
//!   holding a kernel stack: a blocking syscall either rewinds and retries
//!   (`SYS_RETRY`) or commits its result to the saved context before the CPU
//!   switches away (futex wait). So no kernel frame survives a context switch,
//!   and the per-CPU TSS RSP0 stack is all a thread needs.
//! * **Identification** — the scheduler's per-CPU `current` slot holds the tid
//!   (validated against CR3's leader by `usermode::current_user_tid`).
//! * **Lifecycle** — `thread_exit` on a secondary thread leaves a zombie PCB until
//!   `thread_join` reaps it (or the process dies). `thread_exit` on the leader
//!   while other threads live parks the leader; the process exits (code of the
//!   last thread) when its last thread exits. `exit`, `kill`, a fault, or a
//!   failed exec end the whole process: every thread is detached at once
//!   (threads running on other CPUs are condemned there), and the address space
//!   is torn down only after the last CPU running one of them has switched off
//!   it (`Process::exit_pending_cpus`).
//!
//! `ThreadManager` below is the legacy bookkeeping view, kept API-compatible for
//! the loader and the kernel shell's `threads` command; it is now derived from
//! the real PCBs.

use alloc::string::String;
use alloc::vec::Vec;
use lazy_static::lazy_static;
use spin::Mutex;

use super::process::{ProcessState, PROCESS_MANAGER};
use super::scheduler::ProcessId;

/// Thread ID type (shares the pid number space; a leader's tid == its pid).
pub type ThreadId = u64;

/// Thread state
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ThreadState {
    Ready,
    Running,
    Blocked,
    Terminated,
}

/// Thread record (a view of one PCB).
#[derive(Debug, Clone)]
pub struct Thread {
    pub tid: ThreadId,
    pub pid: ProcessId,
    pub name: String,
    pub state: ThreadState,
    pub stack_pointer: u64,
    pub instruction_pointer: u64,
    pub stack_base: u64,
    pub stack_size: usize,
    pub is_main: bool,
}

impl Thread {
    pub fn new(tid: ThreadId, pid: ProcessId, name: String) -> Self {
        Thread {
            tid,
            pid,
            name,
            state: ThreadState::Ready,
            stack_pointer: 0,
            instruction_pointer: 0,
            stack_base: 0,
            stack_size: 0,
            is_main: tid == pid,
        }
    }
}

fn state_of(s: ProcessState) -> ThreadState {
    match s {
        ProcessState::Ready => ThreadState::Ready,
        ProcessState::Running => ThreadState::Running,
        ProcessState::Terminated => ThreadState::Terminated,
        _ => ThreadState::Blocked,
    }
}

/// Legacy thread-bookkeeping facade. Main-thread records registered by the ELF
/// loader use `tid == pid`; listings come from the live PCB table.
pub struct ThreadManager {
    /// Loader-registered main-thread records (entry/stack for diagnostics).
    mains: Vec<Thread>,
}

impl ThreadManager {
    pub const fn new() -> Self {
        ThreadManager { mains: Vec::new() }
    }

    /// Register the main thread of `pid` (its tid is the pid).
    pub fn create_main_thread(&mut self, pid: ProcessId, process_name: &str) -> ThreadId {
        self.mains.retain(|t| t.tid != pid);
        self.mains.push(Thread::new(pid, pid, String::from(process_name)));
        pid
    }

    pub fn get_thread_mut(&mut self, tid: ThreadId) -> Option<&mut Thread> {
        self.mains.iter_mut().find(|t| t.tid == tid)
    }

    /// Drop the records of a dead process (its PCBs are reaped separately).
    pub fn terminate_process_threads(&mut self, pid: ProcessId) {
        self.mains.retain(|t| t.pid != pid);
    }

    /// Snapshot of every live thread (leaders and secondary threads).
    pub fn list_threads(&self) -> Vec<Thread> {
        let tasks = PROCESS_MANAGER.lock().list_tasks();
        tasks
            .into_iter()
            .filter(|p| p.pid != 0)
            .map(|p| {
                let mut t = Thread::new(p.pid, p.tgid, p.name.clone());
                t.state = state_of(p.state);
                t.stack_pointer = p.cpu_context.rsp;
                t.instruction_pointer = p.cpu_context.rip;
                t
            })
            .collect()
    }

    /// tid running on this CPU (best effort; None if the scheduler is busy).
    pub fn current_tid(&self) -> Option<ThreadId> {
        crate::kernel::scheduler::SCHEDULER.try_lock().and_then(|s| s.current_tid())
    }

    pub fn thread_count(&self) -> usize {
        PROCESS_MANAGER
            .lock()
            .list_tasks()
            .iter()
            .filter(|p| p.pid != 0 && p.state != ProcessState::Terminated)
            .count()
    }
}

lazy_static! {
    pub static ref THREAD_MANAGER: Mutex<ThreadManager> = Mutex::new(ThreadManager::new());
}

pub fn init() {}

pub fn thread_count() -> usize {
    THREAD_MANAGER.lock().thread_count()
}

// ── Per-thread CPU state switching ───────────────────────────────────────────

const IA32_FS_BASE: u32 = 0xC000_0100;

/// Load `tid`'s per-thread CPU state on THIS CPU right before it enters Ring 3:
/// its FPU/SSE/AVX registers and its FS base (TLS). Every dispatch path calls it.
pub fn switch_in(tid: ProcessId) {
    let cpu = crate::kernel::smp::cpu_index();
    crate::kernel::fpu::switch_in(cpu, tid);
    let fs = PROCESS_MANAGER.lock().get_process(tid).map_or(0, |p| p.fs_base);
    unsafe {
        x86_64::registers::model_specific::Msr::new(IA32_FS_BASE).write(fs);
    }
}

/// Make `fs_base` live for the CURRENT thread immediately (thread_set_fs_base).
pub fn load_fs_base(fs_base: u64) {
    unsafe {
        x86_64::registers::model_specific::Msr::new(IA32_FS_BASE).write(fs_base);
    }
}
