//! Process Manager - MikroOS
//!
//! Owns all Process Control Blocks (PCBs) and wait queues.
//! Scheduler policy is kept separate in `scheduler.rs`.

use alloc::collections::{BTreeMap, VecDeque};
use alloc::string::String;
use alloc::vec::Vec;

/// Process ID type.
pub type ProcessId = u64;

/// Process lifecycle state.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProcessState {
    Ready,
    Running,
    Waiting,
    Sleeping,
    Blocked,
    Terminated,
}

/// Process scheduling priority.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Priority {
    Low = 0,
    Normal = 1,
    High = 2,
    Critical = 3,
}

/// Saved CPU context for a process.
///
/// `gpr` holds the 15 general-purpose registers in the exact order the timer /
/// syscall interrupt stubs push them (and that `SyscallSavedRegisters` lays out):
/// `rax, rbx, rcx, rdx, rdi, rsi, rbp, r8, r9, r10, r11, r12, r13, r14, r15`.
/// The remaining fields are the CPU-pushed interrupt frame. Together they are a
/// complete snapshot, which is what makes true preemption (resuming a process at
/// an arbitrary instruction with all registers intact) possible.
///
/// aarch64: `gpr` is x0..x30 (x0 = first argument AND return value), `rip` is
/// the EL0 PC (ELR_EL1), `rsp` is SP_EL0 and `rflags` holds SPSR_EL1 (only its
/// NZCV bits are ever restored — see `usermode::resume_task`). `cs`/`ss` keep
/// the placeholder selectors that mark "a user context".
#[derive(Debug, Clone, Copy)]
pub struct CpuContext {
    pub gpr: [u64; GPR_COUNT],
    pub rip: u64,
    pub rsp: u64,
    pub rflags: u64,
    pub cs: u64,
    pub ss: u64,
}

#[cfg(target_arch = "x86_64")]
pub const GPR_COUNT: usize = 15;
#[cfg(target_arch = "aarch64")]
pub const GPR_COUNT: usize = 31;

/// `gpr` index of the register a new thread receives its argument in
/// (`rdi` / `x0`).
#[cfg(target_arch = "x86_64")]
pub const GPR_ARG0: usize = 4;
#[cfg(target_arch = "aarch64")]
pub const GPR_ARG0: usize = 0;

impl CpuContext {
    pub const fn new() -> Self {
        CpuContext {
            gpr: [0; GPR_COUNT],
            rip: 0,
            rsp: 0,
            rflags: 0x202,
            cs: 0,
            ss: 0,
        }
    }
}

/// High-level memory map summary kept in PCB.
#[derive(Debug, Clone)]
pub struct MemoryMapSummary {
    pub code_segments: usize,
    pub data_segments: usize,
    pub bss_segments: usize,
    pub stack_base: u64,
    pub stack_size: usize,
    pub heap_base: u64,
    pub heap_size: usize,
}

/// Process control block.
#[derive(Debug, Clone)]
pub struct Process {
    pub pid: ProcessId,
    pub name: String,
    pub state: ProcessState,
    pub priority: Priority,
    pub stack_pointer: u64,
    pub instruction_pointer: u64,
    pub parent_pid: Option<ProcessId>,
    pub memory_map: Option<MemoryMapSummary>,
    pub cpu_context: CpuContext,
    pub open_files: Vec<String>,
    pub owner_uid: u32,
    pub exit_code: i32,
    /// Physical address of this process's level-4 page table (PML4).
    /// Zero means the process shares the kernel's active page table.
    pub page_table_phys: u64,
    /// Resource accounting for the task manager (monotonic counters):
    /// CPU = timer ticks during which this process was the running process;
    /// disk = bytes read+written through file descriptors; net = bytes sent+recv.
    pub cpu_ticks: u64,
    pub disk_bytes: u64,
    pub net_bytes: u64,
    /// Event-driven IPC: when a `msgrecv_timeout` blocks on an empty mailbox it
    /// records a wake deadline here (0 = not blocked on a message) and is parked
    /// via the normal retry/sleep path. `msgsend` to this pid wakes it immediately
    /// (sub-tick latency); the deadline is the safety net so it always progresses.
    pub msg_deadline: u64,
    /// Zombie bookkeeping (B-2): set once `on_process_exit` has released every
    /// subsystem resource of a Terminated process. Only then may the PCB be reaped
    /// — a cross-CPU kill defers the cleanup to the owning CPU, and reaping before
    /// it runs would lose the PML4 needed to free the address space.
    pub cleanup_done: bool,
    /// True while this process is parked in a blocking `wait()` (SYS_RETRY), so a
    /// child's exit can wake it early without cutting short an unrelated sleep.
    pub child_wait: bool,
    /// Process group id. Inherited from the parent on spawn/fork (a child of
    /// init/idle starts its own group: pgid = pid); changed via `setpgid`.
    pub pgid: ProcessId,
    /// Pending-signal bitmask (bit n = signal n). Only "soft" signals (SIGTERM,
    /// SIGINT, SIGHUP) are ever recorded here; SIGKILL terminates immediately.
    /// Read-and-cleared by `sig_pending()`.
    pub sig_pending: u64,
    /// Escalation deadline (tick) for an unacknowledged soft signal: if the
    /// process hasn't called `sig_pending()` by then it is killed. 0 = none.
    pub sig_deadline: u64,
    /// Outstanding synchronous `msg_call` (None when not in a call).
    pub call: Option<PendingCall>,

    // ── Threads (see `kernel::thread` for the design) ─────────────────────────
    /// Thread-group id: the pid of the process this PCB belongs to. A process's
    /// main thread is its leader (`tgid == pid`); a secondary thread created by
    /// `thread_create` gets its own id from the pid counter (its tid) but shares
    /// the leader's address space, fd table, security context and every other
    /// pid-keyed kernel resource — syscall handlers are always passed the tgid.
    pub tgid: ProcessId,
    /// User FS base (TLS pointer) loaded into IA32_FS_BASE when dispatched.
    pub fs_base: u64,
    /// CPU affinity mask (bit n = logical CPU n). 0 = any CPU.
    pub cpu_mask: u64,
    /// Priority before any priority-inheritance boost.
    pub base_priority: Priority,
    /// Parked on the SYS_RETRY path (a restartable syscall sleeping one tick).
    /// Group-wide wakeups (IPC reply, child exit, join) only wake such threads.
    pub retry_parked: bool,
    /// tid this thread is blocked in `thread_join` on (0 = none).
    pub join_target: ProcessId,
    /// Futex this thread is queued on: (address-space key, user VA).
    pub futex_key: Option<(u64, u64)>,
    /// Set by `futex_wake` when it dequeues this thread (closes the race between
    /// enqueue and commit-to-sleep: a wake that lands in between is not lost).
    pub futex_woken: bool,
    /// The leader called `thread_exit` while other threads were alive: it is
    /// parked (Blocked) forever; the process ends when its last thread exits.
    pub thread_exited: bool,
    /// Deferred group teardown: number of CPUs still condemned to switch off
    /// this (leader's) address space before it may be freed.
    pub exit_pending_cpus: u32,
}

/// State of one in-flight `msg_call` (see `syscall/ipc.rs::sys_msg_call`). Lives
/// on the CALLER's PCB across the SYS_RETRY re-runs; the callee's `msg_reply`
/// fills `reply` and wakes the caller.
#[derive(Debug, Clone)]
pub struct PendingCall {
    /// Kernel-assigned correlation id (globally unique, never 0).
    pub id: u64,
    /// The process the request was delivered to — the only one allowed to reply.
    pub callee: ProcessId,
    /// Tick after which the call fails with ETIMEDOUT (0 = no timeout).
    pub deadline: u64,
    /// The reply payload, once `msg_reply` has posted it.
    pub reply: Option<Vec<u8>>,
}

/// Maximum Terminated PCBs kept around for a parent that hasn't `wait()`ed yet.
/// Beyond this the oldest zombies are reaped (their exit status is lost) so a
/// parent that spawns forever without waiting (e.g. the compositor launching
/// apps) can't leak the process table.
pub const MAX_ZOMBIES: usize = 64;

impl Process {
    pub fn new(pid: ProcessId, name: String, priority: Priority) -> Self {
        Process {
            pid,
            name,
            state: ProcessState::Ready,
            priority,
            stack_pointer: 0,
            instruction_pointer: 0,
            parent_pid: None,
            memory_map: None,
            cpu_context: CpuContext::new(),
            open_files: Vec::new(),
            owner_uid: 0,
            exit_code: 0,
            page_table_phys: 0,
            cpu_ticks: 0,
            disk_bytes: 0,
            net_bytes: 0,
            msg_deadline: 0,
            cleanup_done: false,
            child_wait: false,
            pgid: pid,
            sig_pending: 0,
            sig_deadline: 0,
            call: None,
            tgid: pid,
            fs_base: 0,
            cpu_mask: 0,
            base_priority: priority,
            retry_parked: false,
            join_target: 0,
            futex_key: None,
            futex_woken: false,
            thread_exited: false,
            exit_pending_cpus: 0,
        }
    }

    /// True for a secondary thread (not a process leader).
    #[inline]
    pub fn is_thread(&self) -> bool {
        self.tgid != self.pid
    }
}

/// Maximum secondary threads per process.
pub const MAX_THREADS_PER_PROCESS: usize = 64;

/// Central process manager that owns all PCBs and wait queues.
pub struct ProcessManager {
    next_pid: ProcessId,
    /// The process table, keyed by pid. A map (not a Vec) so get_process /
    /// get_process_mut / reaping are O(log n) instead of O(n) — these are hit
    /// several times per syscall, per fault, and per 100 Hz tick, so the old
    /// linear scan made scheduling O(n²).
    processes: BTreeMap<ProcessId, Process>,
    /// Secondary index: a process's PML4 physical address → its pid, so
    /// `pid_for_page_table` (called on every syscall/fault to identify the running
    /// process by CR3) is O(log n) rather than a full table scan. Maintained by
    /// `set_page_table` (insert/replace) and the reap paths (remove).
    pml4_to_pid: BTreeMap<u64, ProcessId>,
    sleep_queue: VecDeque<(ProcessId, u64)>,
    io_wait_queues: BTreeMap<String, VecDeque<ProcessId>>,
    /// leader pid → its secondary thread ids (live and zombie, until reaped).
    groups: BTreeMap<ProcessId, Vec<ProcessId>>,
    /// Futex wait queues keyed by (address space = leader PML4 phys, user VA).
    futex_queues: BTreeMap<(u64, u64), VecDeque<ProcessId>>,
}

impl ProcessManager {
    pub const fn new() -> Self {
        ProcessManager {
            next_pid: 1,
            processes: BTreeMap::new(),
            pml4_to_pid: BTreeMap::new(),
            sleep_queue: VecDeque::new(),
            io_wait_queues: BTreeMap::new(),
            groups: BTreeMap::new(),
            futex_queues: BTreeMap::new(),
        }
    }

    pub fn init(&mut self) {
        if self.processes.contains_key(&0) {
            return;
        }
        self.processes.insert(0, Process::new(0, String::from("idle"), Priority::Low));
    }

    pub fn create_user_process(
        &mut self,
        name: String,
        priority: Priority,
        entry_point: u64,
        stack_pointer: u64,
        memory_map: Option<MemoryMapSummary>,
        parent_pid: Option<ProcessId>,
        owner_uid: u32,
        open_files: Vec<String>,
        cs: u64,
        ss: u64,
    ) -> ProcessId {
        let pid = self.next_pid;
        self.next_pid += 1;

        let mut process = Process::new(pid, name, priority);
        process.instruction_pointer = entry_point;
        process.stack_pointer = stack_pointer;
        process.cpu_context.rip = entry_point;
        process.cpu_context.rsp = stack_pointer;
        process.cpu_context.cs = cs;
        process.cpu_context.ss = ss;
        process.parent_pid = parent_pid;
        process.memory_map = memory_map;
        process.owner_uid = owner_uid;
        process.open_files = open_files;
        // Process group: inherit the parent's, unless the parent is idle/init (a
        // top-level process leads its own group, pgid = pid — set by `new`).
        if let Some(pp) = parent_pid.filter(|&pp| pp > 1) {
            if let Some(parent) = self.processes.get(&pp) {
                process.pgid = parent.pgid;
            }
        }
        self.processes.insert(pid, process);

        pid
    }

    pub fn get_process(&self, pid: ProcessId) -> Option<&Process> {
        self.processes.get(&pid)
    }

    pub fn get_process_mut(&mut self, pid: ProcessId) -> Option<&mut Process> {
        self.processes.get_mut(&pid)
    }

    /// Every PROCESS (thread-group leader). Secondary threads are hidden — they
    /// are an implementation detail of their process for ps/procinfo/logout.
    pub fn list_processes(&self) -> Vec<Process> {
        self.processes.values().filter(|p| !p.is_thread()).cloned().collect()
    }

    /// Every schedulable task (leaders and secondary threads).
    pub fn list_tasks(&self) -> Vec<Process> {
        self.processes.values().cloned().collect()
    }

    /// DIAGNOSTIC: count processes by run state without cloning — `(sleeping,
    /// blocked, waiting, ready, running)`. Used by the timer heartbeat to show why
    /// the run queue is empty during a freeze (all asleep vs all blocked on IPC).
    pub fn debug_state_counts(&self) -> (usize, usize, usize, usize, usize) {
        let mut c = (0, 0, 0, 0, 0);
        for p in self.processes.values() {
            match p.state {
                ProcessState::Sleeping => c.0 += 1,
                ProcessState::Blocked => c.1 += 1,
                ProcessState::Waiting => c.2 += 1,
                ProcessState::Ready => c.3 += 1,
                ProcessState::Running => c.4 += 1,
                ProcessState::Terminated => {}
            }
        }
        c
    }

    /// DIAGNOSTIC: sleep-queue length and the earliest wake tick (0 if empty).
    /// Comparing this against `now`: if `min_wake <= now` but processes stay
    /// asleep, `on_timer_tick` isn't running; if the queue is SHORTER than the
    /// `Sleeping` count, some process is marked asleep but lost from the queue (a
    /// lost wakeup — it can never be re-readied).
    pub fn debug_sleep_queue(&self) -> (usize, u64) {
        let min = self.sleep_queue.iter().map(|(_, w)| *w).min().unwrap_or(0);
        (self.sleep_queue.len(), min)
    }

    pub fn first_oom_kill_candidate(&self) -> Option<ProcessId> {
        self.processes
            .values()
            .find(|p| p.pid > 1 && !p.is_thread() && p.state != ProcessState::Terminated)
            .map(|p| p.pid)
    }

    pub fn set_state(&mut self, pid: ProcessId, state: ProcessState) {
        if let Some(p) = self.get_process_mut(pid) {
            p.state = state;
        }
    }

    pub fn terminate(&mut self, pid: ProcessId, exit_code: i32) -> bool {
        let init_alive = self
            .processes
            .get(&1)
            .map_or(false, |p| p.state != ProcessState::Terminated);
        for child in self.processes.values_mut() {
            if child.parent_pid == Some(pid) {
                child.parent_pid = if init_alive && pid != 1 { Some(1) } else { None };
            }
        }

        if let Some(p) = self.get_process_mut(pid) {
            if p.state == ProcessState::Terminated {
                return false; // already dead — refuse to "kill" twice
            }
            p.state = ProcessState::Terminated;
            p.exit_code = exit_code;
            // A process killed while sleeping/blocked must leave every wait
            // queue too: a stale entry would later "wake" the dead pid onto the
            // ready queue (and on SMP let two CPUs resume it at once).
            self.sleep_queue.retain(|(q, _)| *q != pid);
            for waiters in self.io_wait_queues.values_mut() {
                waiters.retain(|q| *q != pid);
            }
            self.futex_cancel(pid);
            return true;
        }
        false
    }

    /// Remove a process from the table, dropping its PML4-index entry too.
    fn remove_process(&mut self, pid: ProcessId) -> Option<Process> {
        let p = self.processes.remove(&pid)?;
        if p.page_table_phys != 0 {
            // Only drop the index entry if it still points at THIS pid (a later
            // process may already have reused the freed PML4 frame and claimed it).
            if self.pml4_to_pid.get(&p.page_table_phys) == Some(&pid) {
                self.pml4_to_pid.remove(&p.page_table_phys);
            }
        }
        Some(p)
    }

    /// Reap one zombie child of `parent_pid` (any child if `target_pid` is None),
    /// returning its `(pid, exit_code)`. Only zombies whose exit cleanup has
    /// completed are eligible (see `Process::cleanup_done`).
    pub fn reap_child(&mut self, parent_pid: ProcessId, target_pid: Option<ProcessId>) -> Option<(ProcessId, i32)> {
        let pid = self
            .processes
            .values()
            .find(|p| {
                p.parent_pid == Some(parent_pid)
                    && p.state == ProcessState::Terminated
                    && p.cleanup_done
                    && target_pid.map(|target| target == p.pid).unwrap_or(true)
            })
            .map(|p| p.pid)?;
        let process = self.remove_process(pid)?;
        Some((process.pid, process.exit_code))
    }

    /// Does `parent_pid` have a child (live or zombie) matching `target_pid`
    /// (any child if None)? Decides between blocking and ECHILD in `wait()`.
    pub fn has_child(&self, parent_pid: ProcessId, target_pid: Option<ProcessId>) -> bool {
        match target_pid {
            Some(t) => self.processes.get(&t).map_or(false, |p| p.parent_pid == Some(parent_pid)),
            None => self.processes.values().any(|p| p.parent_pid == Some(parent_pid)),
        }
    }

    /// Mark a Terminated process's exit cleanup complete (it may now be reaped).
    pub fn mark_cleanup_done(&mut self, pid: ProcessId) {
        if let Some(p) = self.get_process_mut(pid) {
            if p.state == ProcessState::Terminated {
                p.cleanup_done = true;
            }
        }
    }

    /// Reap the zombies nobody will ever `wait()` for (B-2): cleaned-up Terminated
    /// processes with no live parent — orphans (reparented to init, which never
    /// waits), children of idle (pid 0), or whose parent is itself dead. Zombies
    /// of a live parent are kept for its `wait()`, except that the total is capped
    /// at `MAX_ZOMBIES`: past that the oldest (lowest pid — pids are monotonic) are
    /// reaped too. `pid` 1 (init) is never reaped.
    pub fn reap_orphan_zombies(&mut self) -> Vec<(ProcessId, i32)> {
        let mut doomed: Vec<ProcessId> = Vec::new();
        let mut kept: Vec<ProcessId> = Vec::new(); // ascending pid order (BTreeMap)
        for p in self.processes.values() {
            if p.pid == 1 || p.state != ProcessState::Terminated || !p.cleanup_done {
                continue;
            }
            let parent_waits = match p.parent_pid {
                Some(pp) if pp > 1 => self
                    .processes
                    .get(&pp)
                    .map_or(false, |q| q.state != ProcessState::Terminated),
                _ => false,
            };
            if parent_waits {
                kept.push(p.pid);
            } else {
                doomed.push(p.pid);
            }
        }
        if kept.len() > MAX_ZOMBIES {
            doomed.extend_from_slice(&kept[..kept.len() - MAX_ZOMBIES]);
        }
        doomed
            .into_iter()
            .filter_map(|pid| self.remove_process(pid).map(|p| (p.pid, p.exit_code)))
            .collect()
    }

    /// Parent of `pid`, if any.
    pub fn parent_of(&self, pid: ProcessId) -> Option<ProcessId> {
        self.get_process(pid).and_then(|p| p.parent_pid)
    }

    /// Flag `pid` as parked in (or leaving) a blocking `wait()`.
    pub fn set_child_wait(&mut self, pid: ProcessId, waiting: bool) {
        if let Some(p) = self.get_process_mut(pid) {
            p.child_wait = waiting;
        }
    }

    /// If `pid` is parked in `wait()` (a child just became reapable), make every
    /// task of its group that is sleeping on the retry path Ready so `wait()`
    /// re-runs now. Returns the tasks to put on the run queue.
    pub fn take_child_waiter(&mut self, pid: ProcessId) -> Vec<ProcessId> {
        let parked = self.get_process(pid).map_or(false, |p| p.child_wait);
        if !parked {
            return Vec::new();
        }
        self.wake_group_parked(pid)
    }

    // ── Signals (minimal: SIGTERM-style pending flag + escalation) ───────────
    /// Record soft signal `sig` as pending for `pid`, arming the escalation
    /// deadline if none is armed yet. Returns false if the process is dead/absent.
    pub fn raise_signal(&mut self, pid: ProcessId, sig: u32, escalate_at: u64) -> bool {
        match self.get_process_mut(pid) {
            Some(p) if p.state != ProcessState::Terminated => {
                p.sig_pending |= 1u64 << (sig & 63);
                if p.sig_deadline == 0 {
                    p.sig_deadline = escalate_at.max(1);
                }
                true
            }
            _ => false,
        }
    }

    /// Read-and-clear `pid`'s pending-signal mask. Acknowledging the signals also
    /// disarms the kill escalation (the process is now responsible for exiting).
    pub fn take_sig_pending(&mut self, pid: ProcessId) -> u64 {
        match self.get_process_mut(pid) {
            Some(p) => {
                p.sig_deadline = 0;
                core::mem::take(&mut p.sig_pending)
            }
            None => 0,
        }
    }

    /// Collect every live process whose soft-signal escalation deadline has passed,
    /// as `(pid, lowest pending signal)`, disarming them. Also returns the earliest
    /// still-armed deadline (0 = none) so the caller can re-arm its fast check.
    pub fn take_due_sig_escalations(&mut self, now: u64) -> (Vec<(ProcessId, u32)>, u64) {
        let mut due = Vec::new();
        let mut next = 0u64;
        for p in self.processes.values_mut() {
            if p.sig_deadline == 0 || p.state == ProcessState::Terminated {
                continue;
            }
            if now >= p.sig_deadline {
                p.sig_deadline = 0;
                due.push((p.pid, p.sig_pending.trailing_zeros().min(63)));
            } else if next == 0 || p.sig_deadline < next {
                next = p.sig_deadline;
            }
        }
        (due, next)
    }

    // ── Process groups ───────────────────────────────────────────────────────
    /// Live (non-Terminated) members of process group `pgid`.
    pub fn group_members(&self, pgid: ProcessId) -> Vec<ProcessId> {
        self.processes
            .values()
            .filter(|p| p.pgid == pgid && !p.is_thread() && p.state != ProcessState::Terminated)
            .map(|p| p.pid)
            .collect()
    }

    pub fn reset_process_context(&mut self, pid: ProcessId) -> bool {
        if let Some(p) = self.get_process_mut(pid) {
            p.cpu_context.rip = p.instruction_pointer;
            p.cpu_context.rsp = p.stack_pointer;
            p.cpu_context.rflags = 0x202;
            p.state = ProcessState::Ready;
            p.exit_code = 0;
            true
        } else {
            false
        }
    }

    pub fn sleep_process(&mut self, pid: ProcessId, wake_tick: u64) {
        self.set_state(pid, ProcessState::Sleeping);
        self.sleep_queue.push_back((pid, wake_tick));
    }

    // ── Event-driven IPC (msgrecv_timeout) ───────────────────────────────────
    /// Current message-wait deadline for `pid` (0 = not blocked on a message).
    pub fn msg_deadline(&self, pid: ProcessId) -> u64 {
        self.get_process(pid).map_or(0, |p| p.msg_deadline)
    }
    pub fn set_msg_deadline(&mut self, pid: ProcessId, deadline: u64) {
        if let Some(p) = self.get_process_mut(pid) {
            p.msg_deadline = deadline;
        }
    }
    pub fn clear_msg_deadline(&mut self, pid: ProcessId) {
        if let Some(p) = self.get_process_mut(pid) {
            p.msg_deadline = 0;
        }
    }
    /// If `pid` is parked waiting for a message (deadline set), wake the task(s)
    /// of its group sleeping on the retry path so `msgrecv_timeout` re-runs now.
    /// Returns the tasks the scheduler must re-queue. The deadline is left for the
    /// retry to clear once it actually consumes the message (or times out).
    pub fn take_msg_waiter(&mut self, pid: ProcessId) -> Vec<ProcessId> {
        let parked = self.get_process(pid).map_or(false, |p| p.msg_deadline != 0);
        if !parked {
            return Vec::new();
        }
        self.wake_group_parked(pid)
    }

    /// Wake a `Sleeping` process early: pull it out of the sleep queue and mark it
    /// Ready so it re-runs before its deadline. Used for targeted RPC wakeups (e.g.
    /// the fsd transport waking the blocked caller the instant its reply is
    /// posted). With threads, the RPC may have been issued by any thread of the
    /// group, so every task of the group parked on the SYS_RETRY path is woken too
    /// (the leader is woken from any sleep, as before). Futex waiters are never
    /// woken here — only `futex_wake` or their timeout ends a futex wait.
    pub fn wake_sleeper(&mut self, pid: ProcessId) -> Vec<ProcessId> {
        self.wake_group_parked(pid)
    }

    /// Shared body of the targeted wakeups above. `pid` may be a leader or a
    /// thread; the whole group is considered.
    fn wake_group_parked(&mut self, pid: ProcessId) -> Vec<ProcessId> {
        let leader = self.tgid_of(pid).unwrap_or(pid);
        let mut cands: Vec<ProcessId> = Vec::new();
        cands.push(leader);
        if let Some(ts) = self.groups.get(&leader) {
            cands.extend(ts.iter().copied());
        }
        let mut woke = Vec::new();
        for t in cands {
            let ok = match self.processes.get(&t) {
                Some(p) => {
                    p.state == ProcessState::Sleeping
                        && p.futex_key.is_none()
                        && (t == leader || p.retry_parked)
                }
                None => false,
            };
            if ok {
                self.unsleep(t);
                woke.push(t);
            }
        }
        woke
    }

    /// Sleeping → Ready (removing the sleep-queue entry). Caller re-queues.
    fn unsleep(&mut self, pid: ProcessId) {
        self.sleep_queue.retain(|(p, _)| *p != pid);
        if let Some(p) = self.processes.get_mut(&pid) {
            p.state = ProcessState::Ready;
            p.retry_parked = false;
        }
    }

    pub fn wait_for_io(&mut self, pid: ProcessId, queue: &str) {
        self.set_state(pid, ProcessState::Waiting);
        self.io_wait_queues
            .entry(String::from(queue))
            .or_insert_with(VecDeque::new)
            .push_back(pid);
    }

    pub fn wake_io(&mut self, queue: &str, max_to_wake: usize) -> Vec<ProcessId> {
        let mut woke = Vec::new();
        let mut to_ready = Vec::new();
        if let Some(waiters) = self.io_wait_queues.get_mut(queue) {
            for _ in 0..max_to_wake {
                if let Some(pid) = waiters.pop_front() {
                    to_ready.push(pid);
                    woke.push(pid);
                } else {
                    break;
                }
            }
        }
        for pid in &to_ready {
            self.set_state(*pid, ProcessState::Ready);
        }
        woke
    }

    /// Update the saved CPU context for a process (called on preemption).
    pub fn save_context(
        &mut self,
        pid: ProcessId,
        rip: u64,
        rsp: u64,
        rflags: u64,
        cs: u64,
        ss: u64,
    ) {
        if let Some(p) = self.get_process_mut(pid) {
            p.cpu_context.rip = rip;
            p.cpu_context.rsp = rsp;
            p.cpu_context.rflags = rflags;
            p.cpu_context.cs = cs;
            p.cpu_context.ss = ss;
        }
    }

    /// Replace a process's entire saved register snapshot (preemption save).
    pub fn save_full_context(&mut self, pid: ProcessId, ctx: CpuContext) {
        if let Some(p) = self.get_process_mut(pid) {
            p.cpu_context = ctx;
        }
    }

    /// Overwrite a process's saved `rax` (GPR index 0) in its full-context
    /// snapshot. The syscall entry stub snapshots the *full* register file with
    /// `rax` = the syscall NUMBER; after the handler runs, the result is iret'd via
    /// the stub's own copy, but the snapshot here keeps the number. If the process
    /// is later resumed through the full-context path (`resume_task`, e.g. after
    /// another process exits and the scheduler re-dispatches this one), it would
    /// come back with `rax` = the syscall number instead of the result. Syncing
    /// the saved `rax` to the return value fixes that — without it, e.g. `msgrecv`
    /// (#82) intermittently "returns" 82 and the GUI terminal panics slicing
    /// `buf[..82]` over a 64-byte buffer.
    pub fn set_saved_rax(&mut self, pid: ProcessId, rax: u64) {
        if let Some(p) = self.get_process_mut(pid) {
            p.cpu_context.gpr[0] = rax;
        }
    }

    /// Read a process's full saved register snapshot (`CpuContext` is `Copy`).
    pub fn full_context(&self, pid: ProcessId) -> Option<CpuContext> {
        self.get_process(pid).map(|p| p.cpu_context)
    }

    /// Find the process whose private PML4 matches `phys` (i.e. the one whose
    /// address space is currently active in CR3). Ignores pid 0 / shared tables.
    pub fn pid_for_page_table(&self, phys: u64) -> Option<ProcessId> {
        if phys == 0 {
            return None;
        }
        // O(log n) index lookup, then verify the entry is still valid (right phys,
        // live process) — the index can hold a stale mapping for a terminated-but-
        // unreaped process until its PML4 frame is reused.
        let pid = *self.pml4_to_pid.get(&phys)?;
        let p = self.processes.get(&pid)?;
        if p.page_table_phys == phys && p.state != ProcessState::Terminated {
            Some(pid)
        } else {
            None
        }
    }

    /// Store the physical address of a process's PML4 page table, keeping the
    /// `pml4_to_pid` index in sync (drop any prior mapping for this pid, install
    /// the new one). A fresh PML4 frame may reuse a freed one, so the new owner
    /// always overwrites the index for `phys`.
    pub fn set_page_table(&mut self, pid: ProcessId, phys: u64) {
        let old = self.get_process(pid).map(|p| p.page_table_phys).unwrap_or(0);
        if let Some(p) = self.get_process_mut(pid) {
            p.page_table_phys = phys;
        } else {
            return;
        }
        if old != 0 && self.pml4_to_pid.get(&old) == Some(&pid) {
            self.pml4_to_pid.remove(&old);
        }
        if phys != 0 {
            self.pml4_to_pid.insert(phys, pid);
        }
    }

    /// Resource accounting bumps for the task manager.
    pub fn add_cpu_tick(&mut self, pid: ProcessId) {
        // A thread's CPU time is charged to its process (what ps / the task
        // manager / the sandbox CPU budget see).
        let pid = self.tgid_of(pid).unwrap_or(pid);
        if let Some(p) = self.get_process_mut(pid) {
            p.cpu_ticks = p.cpu_ticks.saturating_add(1);
        }
    }
    pub fn add_disk_bytes(&mut self, pid: ProcessId, n: u64) {
        if let Some(p) = self.get_process_mut(pid) {
            p.disk_bytes = p.disk_bytes.saturating_add(n);
        }
    }
    pub fn add_net_bytes(&mut self, pid: ProcessId, n: u64) {
        if let Some(p) = self.get_process_mut(pid) {
            p.net_bytes = p.net_bytes.saturating_add(n);
        }
    }

    /// The physical address of a process's PML4 (0 / None if unset), for the
    /// address-space teardown to reclaim its frames on exit.
    pub fn page_table_phys_of(&self, pid: ProcessId) -> Option<u64> {
        self.get_process(pid)
            .map(|p| p.page_table_phys)
            .filter(|&phys| phys != 0)
    }

    pub fn on_timer_tick(&mut self, now_tick: u64) -> Vec<ProcessId> {
        let mut woke = Vec::new();
        let mut remaining = VecDeque::new();

        while let Some((pid, wake_tick)) = self.sleep_queue.pop_front() {
            if now_tick >= wake_tick {
                // Never resurrect a pid that has since died or been reaped.
                let alive = self.get_process(pid).map_or(false, |p| p.state != ProcessState::Terminated);
                if !alive {
                    continue;
                }
                // A futex wait that timed out: leave the futex queue and return
                // ETIMEDOUT (-110) from `futex_wait`.
                if self.get_process(pid).map_or(false, |p| p.futex_key.is_some()) {
                    self.futex_cancel(pid);
                    self.set_saved_rax(pid, (-110i64) as u64);
                }
                if let Some(p) = self.get_process_mut(pid) {
                    p.retry_parked = false;
                }
                self.set_state(pid, ProcessState::Ready);
                woke.push(pid);
            } else {
                remaining.push_back((pid, wake_tick));
            }
        }

        self.sleep_queue = remaining;
        woke
    }

    // ── Threads ──────────────────────────────────────────────────────────────

    /// The thread-group (process) id of task `pid`.
    pub fn tgid_of(&self, pid: ProcessId) -> Option<ProcessId> {
        self.processes.get(&pid).map(|p| p.tgid)
    }

    /// Create a secondary thread of process `leader` that enters Ring 3 at
    /// `entry` with `rsp = stack_ptr` and `rdi = arg`. It shares the leader's
    /// address space (same PML4, NOT entered in the CR3 index — CR3 still maps to
    /// the leader) and inherits its name, priority, uid, process group and CPU
    /// mask. Returns the new tid. The caller admits it to the run queue.
    pub fn create_thread(
        &mut self,
        leader: ProcessId,
        entry: u64,
        stack_ptr: u64,
        arg: u64,
        cs: u64,
        ss: u64,
    ) -> Result<ProcessId, &'static str> {
        let (name, priority, base_priority, uid, pgid, pml4, mask, mem) = {
            let l = self.processes.get(&leader).ok_or("no such process")?;
            if l.state == ProcessState::Terminated || l.is_thread() {
                return Err("not a live process");
            }
            if l.page_table_phys == 0 {
                return Err("process has no address space");
            }
            (l.name.clone(), l.priority, l.base_priority, l.owner_uid, l.pgid, l.page_table_phys, l.cpu_mask, l.memory_map.clone())
        };
        let live = self
            .groups
            .get(&leader)
            .map_or(0, |v| v.iter().filter(|t| self.processes.get(t).map_or(false, |p| p.state != ProcessState::Terminated)).count());
        if live >= MAX_THREADS_PER_PROCESS {
            return Err("too many threads");
        }
        let tid = self.next_pid;
        self.next_pid += 1;
        let mut t = Process::new(tid, name, priority);
        t.base_priority = base_priority;
        t.tgid = leader;
        t.owner_uid = uid;
        t.pgid = pgid;
        t.cpu_mask = mask;
        t.memory_map = mem;
        t.page_table_phys = pml4; // shared; deliberately not in pml4_to_pid
        t.instruction_pointer = entry;
        t.stack_pointer = stack_ptr;
        t.cpu_context.rip = entry;
        t.cpu_context.rsp = stack_ptr;
        t.cpu_context.gpr[GPR_ARG0] = arg; // rdi / x0
        t.cpu_context.cs = cs;
        t.cpu_context.ss = ss;
        t.cpu_context.rflags = 0x202;
        self.processes.insert(tid, t);
        self.groups.entry(leader).or_insert_with(Vec::new).push(tid);
        Ok(tid)
    }

    /// Secondary threads of `leader` that have not exited.
    pub fn live_threads(&self, leader: ProcessId) -> Vec<ProcessId> {
        self.groups
            .get(&leader)
            .map(|v| {
                v.iter()
                    .copied()
                    .filter(|t| self.processes.get(t).map_or(false, |p| p.state != ProcessState::Terminated))
                    .collect()
            })
            .unwrap_or_default()
    }

    /// Mark one secondary thread exited (a zombie until joined or until its
    /// process is torn down), scrubbing it from every wait queue.
    pub fn terminate_thread(&mut self, tid: ProcessId, exit_code: i32) -> bool {
        match self.processes.get_mut(&tid) {
            Some(p) if p.is_thread() && p.state != ProcessState::Terminated => {
                p.state = ProcessState::Terminated;
                p.exit_code = exit_code;
                p.retry_parked = false;
                p.join_target = 0;
            }
            _ => return false,
        }
        self.sleep_queue.retain(|(q, _)| *q != tid);
        for waiters in self.io_wait_queues.values_mut() {
            waiters.retain(|q| *q != tid);
        }
        self.futex_cancel(tid);
        true
    }

    /// Remove a joined (Terminated) thread's PCB. Returns its exit code.
    pub fn reap_thread(&mut self, tid: ProcessId) -> Option<i32> {
        let p = self.processes.get(&tid)?;
        if !p.is_thread() || p.state != ProcessState::Terminated {
            return None;
        }
        let leader = p.tgid;
        let code = p.exit_code;
        self.processes.remove(&tid);
        if let Some(v) = self.groups.get_mut(&leader) {
            v.retain(|t| *t != tid);
            if v.is_empty() {
                self.groups.remove(&leader);
            }
        }
        Some(code)
    }

    /// Drop every secondary-thread PCB of `leader` (process teardown). Returns
    /// the removed tids.
    pub fn remove_group_threads(&mut self, leader: ProcessId) -> Vec<ProcessId> {
        let tids = self.groups.remove(&leader).unwrap_or_default();
        for t in &tids {
            self.sleep_queue.retain(|(q, _)| q != t);
            for waiters in self.io_wait_queues.values_mut() {
                waiters.retain(|q| q != t);
            }
            self.futex_cancel(*t);
            self.processes.remove(t);
        }
        tids
    }

    /// Wake threads blocked in `thread_join(tid)` (they re-run the join and reap).
    pub fn wake_joiners(&mut self, tid: ProcessId) -> Vec<ProcessId> {
        let leader = match self.tgid_of(tid) {
            Some(l) => l,
            None => return Vec::new(),
        };
        let mut cands: Vec<ProcessId> = alloc::vec![leader];
        if let Some(ts) = self.groups.get(&leader) {
            cands.extend(ts.iter().copied());
        }
        let mut woke = Vec::new();
        for t in cands {
            let ok = self
                .processes
                .get(&t)
                .map_or(false, |p| p.join_target == tid && p.state == ProcessState::Sleeping && p.futex_key.is_none());
            if ok {
                self.unsleep(t);
                woke.push(t);
            }
        }
        woke
    }

    // ── Futexes ──────────────────────────────────────────────────────────────

    /// Step 1 of `futex_wait`: queue `tid` on `key` BEFORE the caller re-reads
    /// the user word, so a `futex_wake` racing with that read is never lost (it
    /// dequeues us and sets `futex_woken`, which step 3 then observes).
    pub fn futex_enqueue(&mut self, tid: ProcessId, key: (u64, u64)) {
        self.futex_cancel(tid);
        if let Some(p) = self.processes.get_mut(&tid) {
            p.futex_key = Some(key);
            p.futex_woken = false;
        }
        self.futex_queues.entry(key).or_insert_with(VecDeque::new).push_back(tid);
    }

    /// Remove `tid` from whatever futex queue it is on (no-op if none).
    pub fn futex_cancel(&mut self, tid: ProcessId) {
        let key = match self.processes.get_mut(&tid) {
            Some(p) => p.futex_key.take(),
            None => None,
        };
        let key = match key {
            Some(k) => k,
            None => return,
        };
        if let Some(q) = self.futex_queues.get_mut(&key) {
            q.retain(|t| *t != tid);
            if q.is_empty() {
                self.futex_queues.remove(&key);
            }
        }
    }

    /// Step 3 of `futex_wait`: commit to sleeping until `deadline` (tick;
    /// `u64::MAX` = forever). Returns false — and does not sleep — if a wake
    /// already dequeued us in between.
    pub fn futex_commit_sleep(&mut self, tid: ProcessId, deadline: u64) -> bool {
        let woken = match self.processes.get_mut(&tid) {
            Some(p) => {
                if p.futex_woken || p.futex_key.is_none() {
                    p.futex_woken = false;
                    true
                } else {
                    false
                }
            }
            None => true,
        };
        if woken {
            self.futex_cancel(tid);
            return false;
        }
        self.set_state(tid, ProcessState::Sleeping);
        self.sleep_queue.push_back((tid, deadline));
        true
    }

    /// Dequeue up to `n` waiters of `key`. Each is marked woken; sleeping ones
    /// are made Ready and returned in the first list (to be re-queued). The second
    /// value is the total number of waiters dequeued.
    pub fn futex_wake(&mut self, key: (u64, u64), n: usize) -> (Vec<ProcessId>, usize) {
        let mut ready = Vec::new();
        let mut count = 0usize;
        while count < n {
            let tid = match self.futex_queues.get_mut(&key).and_then(|q| q.pop_front()) {
                Some(t) => t,
                None => break,
            };
            let sleeping = match self.processes.get_mut(&tid) {
                Some(p) if p.state != ProcessState::Terminated => {
                    p.futex_key = None;
                    p.futex_woken = true;
                    p.state == ProcessState::Sleeping
                }
                _ => continue,
            };
            if sleeping {
                self.sleep_queue.retain(|(q, _)| *q != tid);
                if let Some(p) = self.processes.get_mut(&tid) {
                    p.futex_woken = false;
                    p.state = ProcessState::Ready;
                }
                ready.push(tid);
            }
            count += 1;
        }
        if self.futex_queues.get(&key).map_or(false, |q| q.is_empty()) {
            self.futex_queues.remove(&key);
        }
        (ready, count)
    }

    /// Number of live futex queues (diagnostics).
    pub fn futex_queue_count(&self) -> usize {
        self.futex_queues.len()
    }
}

/// The process table. An owner-tracking spinlock (deadlock diagnostics, see
/// `spinlock.rs`); interrupt handlers take it, so take it with IF=0.
pub static PROCESS_MANAGER: super::spinlock::TrackedMutex<ProcessManager> =
    super::spinlock::TrackedMutex::new("PROCESS_MANAGER", true, ProcessManager::new());

pub fn init() {
    PROCESS_MANAGER.lock().init();
}
