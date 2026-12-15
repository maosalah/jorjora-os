//! Process Scheduler - MikroOS
//!
//! Scheduling policy and dispatch queues.
//! PCB ownership lives in `process.rs`; generic blocking in `waitq.rs`.
//!
//! **Per-CPU run queues.** Every CPU owns one FIFO per priority level. A task
//! made runnable is placed on a CPU chosen by [`Scheduler::choose_cpu`]: among
//! the CPUs its affinity mask allows, the least loaded one (queued + running),
//! preferring the CPU it last ran on when that is as good (cache warmth). If
//! that CPU is idle and is not the caller, it is kicked with a reschedule IPI
//! (`smp::kick_cpu`) so it dispatches at once instead of at its next tick.
//!
//! **Work stealing / load balancing.** A CPU whose own queue is empty steals
//! from the busiest other queue (cold end first) a task it is allowed to run;
//! a CPU that does have work still pulls one task from a queue that is at
//! least two longer than its own, so queues converge under load.
//!
//! **Priorities and aging.** Highest level first, FIFO within a level. To keep
//! lower levels from starving, a queued task that has waited at least
//! `AGING_TICKS × (level gap)` ticks behind higher-priority work is picked
//! next regardless (one turn; it is re-queued at its own level afterwards).
//! User priority is set through `nice` (`set_nice`, syscalls 294/295).
//!
//! All of this is still protected by the single `SCHEDULER` lock (now an
//! owner-tracking `TrackedMutex`); the queues are per-CPU for placement,
//! affinity and locality, not yet for lock scalability.

use alloc::collections::{BTreeMap, VecDeque};
use alloc::string::String;
use alloc::vec::Vec;

use super::process;
use super::spinlock::TrackedMutex;

pub use super::process::{CpuContext, MemoryMapSummary, Priority, Process, ProcessId, ProcessState};

/// Number of CPUs the scheduler tracks a `current` process for (matches the
/// per-CPU GDT/TSS budget). Index 0 = BSP.
const NCPU: usize = crate::kernel::gdt::MAX_CPUS;
/// Priority levels (Low=0 … Critical=3).
const NPRIO: usize = 4;
/// A queued task that has waited this many ticks per priority level of gap
/// behind higher-priority work is run next (anti-starvation aging).
pub const AGING_TICKS: u64 = 20;
/// A task woken from a wait queue preempts the task running on its CPU (same
/// or lower priority) only once that task has run at least this long.
pub const WAKE_PREEMPT_MIN_NS: u64 = 2_000_000;

/// Per-CPU scheduling counters (diagnostics, `sched_stats` syscall).
#[derive(Clone, Copy, Default)]
pub struct CpuSchedStats {
    pub dispatches: u64,
    pub steals: u64,
    pub migrations: u64,
    pub aged_picks: u64,
    pub balance_pulls: u64,
    pub kicks_sent: u64,
}

/// One CPU's ready queues: `(tid, tick it was queued)` per priority level.
struct RunQueue {
    q: [VecDeque<(ProcessId, u64)>; NPRIO],
}

impl RunQueue {
    const fn new() -> Self {
        RunQueue { q: [VecDeque::new(), VecDeque::new(), VecDeque::new(), VecDeque::new()] }
    }
    fn len(&self) -> usize {
        self.q.iter().map(|q| q.len()).sum()
    }
    fn contains(&self, t: ProcessId) -> bool {
        self.q.iter().any(|q| q.iter().any(|e| e.0 == t))
    }
    fn remove(&mut self, t: ProcessId) {
        for q in &mut self.q {
            q.retain(|e| e.0 != t);
        }
    }
}

/// Scheduler state (policy-only).
pub struct Scheduler {
    /// Per-CPU run queues (see module doc).
    rq: [RunQueue; NCPU],
    /// The TASK (thread id; a process's main thread has tid == pid) currently
    /// running on each CPU (index = logical cpu id). Only ever written for CPU
    /// `c` by CPU `c` itself, except `clear_current_pid` on a cross-CPU kill.
    current: [Option<ProcessId>; NCPU],
    /// Thread-group (process) id of `current[cpu]` (0 when idle), cached so the
    /// hot "which process is this CPU running" query needs no PCB lookup.
    current_tgid: [ProcessId; NCPU],
    /// CPU-affinity masks for tasks that have one (bit n = logical CPU n). Absent
    /// = may run anywhere. Kept here (not only in the PCB) so placement and
    /// picking need no PROCESS_MANAGER lock.
    affinity: BTreeMap<ProcessId, u64>,
    /// CPU each task last ran on (placement preference / migration count).
    last_cpu: BTreeMap<ProcessId, u8>,
    /// Per-task nice value (absent = 0).
    nice: BTreeMap<ProcessId, i8>,
    stats: [CpuSchedStats; NCPU],
    /// `timer::now_ns()` when each CPU's current task was dispatched.
    dispatch_ns: [u64; NCPU],
    /// Priority level of each CPU's current task (wake-preemption check).
    current_prio: [u8; NCPU],
}

/// Map a nice value (-20..=19) to a scheduling priority level.
pub fn nice_to_priority(nice: i8) -> Priority {
    if nice <= -15 {
        Priority::Critical
    } else if nice < 0 {
        Priority::High
    } else if nice < 10 {
        Priority::Normal
    } else {
        Priority::Low
    }
}

#[inline]
fn now_tick() -> u64 {
    crate::kernel::interrupts::get_ticks()
}

impl Scheduler {
    pub const fn new() -> Self {
        Scheduler {
            rq: [const { RunQueue::new() }; NCPU],
            current: [None; NCPU],
            current_tgid: [0; NCPU],
            affinity: BTreeMap::new(),
            last_cpu: BTreeMap::new(),
            nice: BTreeMap::new(),
            stats: [CpuSchedStats {
                dispatches: 0, steals: 0, migrations: 0, aged_picks: 0, balance_pulls: 0, kicks_sent: 0,
            }; NCPU],
            dispatch_ns: [0; NCPU],
            current_prio: [0; NCPU],
        }
    }

    /// Install `tid` (of process `tgid`) as `cpu`'s current task.
    fn set_current(&mut self, cpu: usize, tid: Option<ProcessId>, tgid: ProcessId) {
        if cpu < NCPU {
            self.current[cpu] = tid;
            self.current_tgid[cpu] = if tid.is_some() { tgid } else { 0 };
            if let Some(t) = tid {
                self.dispatch_ns[cpu] = crate::kernel::timer::now_ns();
                self.stats[cpu].dispatches += 1;
                let prev = self.last_cpu.insert(t, cpu as u8);
                if prev.map_or(false, |p| p as usize != cpu) {
                    self.stats[cpu].migrations += 1;
                }
            }
        }
    }

    /// Take `cpu`'s current task off it. When `cpu` is THIS cpu the task's FPU
    /// state is live in our registers, so save it before anyone else can dispatch
    /// it (eager FPU switch, see `fpu.rs`).
    fn vacate(&mut self, cpu: usize) -> Option<ProcessId> {
        if cpu >= NCPU {
            return None;
        }
        let old = self.current[cpu].take();
        self.current_tgid[cpu] = 0;
        if let Some(t) = old {
            if cpu == self.cpu() {
                crate::kernel::fpu::save_if_live(cpu, t);
            }
        }
        old
    }

    /// Logical id of the CPU executing this scheduler call.
    #[inline]
    fn cpu(&self) -> usize {
        let i = crate::kernel::smp::cpu_index();
        if i < NCPU { i } else { 0 }
    }

    /// Clear `pid` from whichever CPU has it as `current` (a pid runs on at most one
    /// CPU). Used by off-runqueue transitions that may target a process running on
    /// a *different* CPU than the caller (kill, sleep, io-wait, reset).
    fn clear_current_pid(&mut self, pid: ProcessId) {
        for c in 0..NCPU {
            if self.current[c] == Some(pid) {
                self.vacate(c);
            }
        }
    }

    /// Logical id of the CPU currently running `pid`, if any.
    pub fn cpu_running(&self, pid: ProcessId) -> Option<usize> {
        self.current.iter().position(|s| *s == Some(pid))
    }

    /// CPUs that are online and dispatching (bit n = logical CPU n).
    fn online_mask(&self) -> u64 {
        let m = crate::kernel::smp::online_mask() & (((1u128 << NCPU) - 1) as u64);
        if m == 0 { 1 } else { m }
    }

    /// CPUs task `t` may run on right now.
    fn allowed_mask(&self, t: ProcessId) -> u64 {
        let online = self.online_mask();
        match self.affinity.get(&t) {
            Some(m) if m & online != 0 => m & online,
            _ => online,
        }
    }

    #[inline]
    fn may_run_on(&self, t: ProcessId, cpu: usize) -> bool {
        match self.affinity.get(&t) {
            Some(m) => cpu < 64 && m & (1u64 << cpu) != 0,
            None => true,
        }
    }

    fn load(&self, cpu: usize) -> usize {
        self.rq[cpu].len() + self.current[cpu].is_some() as usize
    }

    /// Pick the CPU whose queue a newly runnable `t` goes on (module doc).
    fn choose_cpu(&self, t: ProcessId) -> usize {
        let allowed = self.allowed_mask(t);
        let mut best = usize::MAX;
        let mut best_load = usize::MAX;
        for c in 0..NCPU {
            if allowed & (1u64 << c) == 0 {
                continue;
            }
            let l = self.load(c);
            if l < best_load {
                best = c;
                best_load = l;
            }
        }
        if best == usize::MAX {
            return 0;
        }
        if let Some(&lc) = self.last_cpu.get(&t) {
            let lc = lc as usize;
            if lc < NCPU && allowed & (1u64 << lc) != 0 && self.load(lc) <= best_load {
                return lc;
            }
        }
        best
    }

    /// Put runnable `t` on `cpu`'s queue at level `prio`, kicking `cpu` if it
    /// is idle and remote.
    fn push_ready(&mut self, cpu: usize, t: ProcessId, prio: usize) {
        let cpu = if cpu < NCPU { cpu } else { 0 };
        self.rq[cpu].q[prio.min(NPRIO - 1)].push_back((t, now_tick()));
        let me = self.cpu();
        if cpu != me && self.current[cpu].is_none() && crate::kernel::smp::is_smp() {
            if crate::kernel::smp::kick_cpu(cpu) {
                self.stats[me].kicks_sent += 1;
            }
        }
    }

    /// Enqueue `pid` into its priority's ready queue (priority looked up once).
    fn enqueue_ready(&mut self, pid: ProcessId) {
        let prio = match process::PROCESS_MANAGER.lock().get_process(pid) {
            Some(p) if p.state != process::ProcessState::Terminated && !p.thread_exited => p.priority as usize,
            _ => return, // reaped or dead: never put a ghost on the run queue
        };
        if self.rq.iter().any(|r| r.contains(pid)) {
            return; // already queued — a duplicate would let it run twice
        }
        let cpu = self.choose_cpu(pid);
        self.push_ready(cpu, pid, prio);
    }

    /// Re-queue the task that was running on THIS cpu (it stays local: warm cache).
    fn requeue_local(&mut self, pid: ProcessId, prio: usize) {
        let cpu = self.cpu();
        let cpu = if self.may_run_on(pid, cpu) { cpu } else { self.choose_cpu(pid) };
        self.push_ready(cpu, pid, prio);
    }

    /// Remove `pid` from every ready queue (state transition off the run queue).
    fn ready_remove(&mut self, pid: ProcessId) {
        for r in &mut self.rq {
            r.remove(pid);
        }
    }

    fn ready_len(&self) -> usize {
        self.rq.iter().map(|r| r.len()).sum()
    }

    pub fn init(&mut self) {
        process::init();
    }

    pub fn create_process(&mut self, name: String, priority: Priority) -> ProcessId {
        // A bookkeeping entry (built-in service, script, `ps`-visible task): it
        // has no entry point, stack or segments (cs = ss = 0), so it must NOT be
        // runnable. Enqueuing it let the timer's preempt path iretq into cs=0 —
        // a kernel #GP panic reachable from the shell's `spawn` command.
        self.create_user_process(name, priority, 0, 0, None, 0, Vec::new(), 0, 0)
    }

    /// Admit a fully-constructed process to the run queue. Separate from
    /// `create_user_process` so the ELF loader can finish building the address
    /// space FIRST: under SMP another CPU must never dispatch a process whose page
    /// table isn't installed yet (it would run on the wrong CR3 and #PF at entry).
    pub fn admit(&mut self, pid: ProcessId) {
        self.enqueue_ready(pid);
    }

    pub fn create_user_process(
        &mut self,
        name: String,
        priority: Priority,
        entry_point: u64,
        stack_pointer: u64,
        memory_map: Option<MemoryMapSummary>,
        owner_uid: u32,
        open_files: Vec<String>,
        cs: u64,
        ss: u64,
    ) -> ProcessId {
        // The parent is the calling PROCESS (thread-group leader), never a
        // secondary thread's tid — `wait()` looks children up by process id.
        let cpu = self.cpu();
        let parent_pid = self.current[cpu].map(|_| self.current_tgid[cpu]).or_else(|| {
            let pm = process::PROCESS_MANAGER.lock();
            if pm.get_process(1).is_some() {
                Some(1)
            } else {
                None
            }
        });

        let pid = {
            let mut pm = process::PROCESS_MANAGER.lock();
            pm.create_user_process(
                name,
                priority,
                entry_point,
                stack_pointer,
                memory_map,
                parent_pid,
                owner_uid,
                open_files,
                cs,
                ss,
            )
        };

        // Per-task FPU/SSE/AVX save area (eager context switch, see fpu.rs).
        crate::kernel::fpu::alloc_for(pid);

        // NOTE: deliberately NOT admitted to the run queue here. The ELF loader
        // builds the address space after this returns and calls `admit(pid)` only
        // once the process is fully runnable (see kernel::elf::create_process). This
        // closes an SMP race where an AP dispatched a half-constructed process.
        pid
    }

    pub fn schedule(&mut self) -> Option<Process> {
        let cpu = self.cpu();
        if let Some(current_pid) = self.vacate(cpu) {
            // Capture priority + requeue under one lock, then release before
            // pushing (enqueue would re-lock; the spin Mutex isn't re-entrant).
            let prio = {
                let mut pm = process::PROCESS_MANAGER.lock();
                match pm.get_process(current_pid) {
                    Some(p) if p.state == ProcessState::Running => {
                        let prio = p.priority as usize;
                        pm.set_state(current_pid, ProcessState::Ready);
                        Some(prio)
                    }
                    _ => None,
                }
            };
            if let Some(prio) = prio {
                self.requeue_local(current_pid, prio);
            }
        }

        let next_pid = self.pick_next_ready_pid(cpu)?;

        let next = {
            let mut pm = process::PROCESS_MANAGER.lock();
            pm.set_state(next_pid, ProcessState::Running);
            pm.get_process(next_pid).cloned()
        };

        let tgid = next.as_ref().map_or(next_pid, |p| p.tgid);
        self.current_prio[cpu] = next.as_ref().map_or(1, |p| p.priority as u8);
        self.set_current(cpu, Some(next_pid), tgid);
        next
    }

    /// Preemptive round-robin switch driven from the timer.
    ///
    /// `running_pid` is the process actually on the CPU (identified by CR3, not
    /// by the possibly-stale `current_process`). It is marked Ready and requeued,
    /// then the highest-priority ready process is selected and marked Running.
    /// Returns the pid to run next (which may be `running_pid` if it is the only
    /// runnable process — in that case the caller performs no context switch).
    pub fn preempt_switch(&mut self, running_pid: ProcessId) -> ProcessId {
        // Requeue the running process only if it was actually Running (⟹ not
        // already in a ready queue), capturing its priority under the same lock so
        // the enqueue below needs no second lock and no O(n) `contains` guard.
        let prio = {
            let mut pm = process::PROCESS_MANAGER.lock();
            match pm.get_process(running_pid) {
                Some(p) if p.state == ProcessState::Running => {
                    let prio = p.priority as usize;
                    pm.set_state(running_pid, ProcessState::Ready);
                    Some(prio)
                }
                _ => None,
            }
        };
        if let Some(prio) = prio {
            self.requeue_local(running_pid, prio);
        }
        let cpu = self.cpu();
        let next = self.pick_next_ready_pid(cpu).unwrap_or(running_pid);
        if next != running_pid {
            // Switching away: the outgoing task's FPU state is live here.
            crate::kernel::fpu::save_if_live(cpu, running_pid);
            // It may have been queued remotely (affinity) — make sure it isn't
            // left Running-but-unqueued if the pick fell back to it.
        } else {
            // Fell back to the running task: drop the copy we just queued.
            self.ready_remove(running_pid);
        }
        let (tgid, nprio) = {
            let mut pm = process::PROCESS_MANAGER.lock();
            pm.set_state(next, ProcessState::Running);
            (pm.tgid_of(next).unwrap_or(next), pm.get_process(next).map_or(1, |p| p.priority as u8))
        };
        let prev = self.current[cpu];
        let prev_ns = self.dispatch_ns[cpu];
        self.current_prio[cpu] = nprio;
        self.set_current(cpu, Some(next), tgid);
        if prev == Some(next) {
            // Not a real dispatch: keep its slice start.
            self.stats[cpu].dispatches -= 1;
            self.dispatch_ns[cpu] = prev_ns;
        }
        next
    }

    pub fn save_current_user_context(
        &mut self,
        rip: u64,
        rsp: u64,
        rflags: u64,
        cs: u64,
        ss: u64,
    ) {
        if let Some(pid) = self.current[self.cpu()].filter(|pid| *pid != 0) {
            process::PROCESS_MANAGER.lock().save_context(pid, rip, rsp, rflags, cs, ss);
        }
    }

    /// Next task for `cpu`: local queue (with aging and pull balancing), else
    /// steal from the busiest other CPU.
    fn pick_next_ready_pid(&mut self, cpu: usize) -> Option<ProcessId> {
        let cpu = if cpu < NCPU { cpu } else { 0 };
        let now = now_tick();
        if let Some(t) = self.pick_local(cpu, now) {
            self.balance_pull(cpu);
            return Some(t);
        }
        self.steal(cpu)
    }

    fn pick_local(&mut self, cpu: usize, now: u64) -> Option<ProcessId> {
        let h = (0..NPRIO).rev().find(|&l| !self.rq[cpu].q[l].is_empty())?;
        // Aging: a lower-level head that has waited long enough runs first.
        for l in 0..h {
            if let Some(&(t, since)) = self.rq[cpu].q[l].front() {
                if now.saturating_sub(since) >= AGING_TICKS * (h - l) as u64 && self.may_run_on(t, cpu) {
                    self.rq[cpu].q[l].pop_front();
                    self.stats[cpu].aged_picks += 1;
                    return Some(t);
                }
            }
        }
        for l in (0..=h).rev() {
            let pos = {
                let aff = &self.affinity;
                let bit = if cpu < 64 { 1u64 << cpu } else { 0 };
                self.rq[cpu].q[l].iter().position(|e| aff.get(&e.0).map_or(true, |m| m & bit != 0))
            };
            if let Some(pos) = pos {
                return self.rq[cpu].q[l].remove(pos).map(|e| e.0);
            }
        }
        None
    }

    /// Take one task (highest level, cold end first) that may run on `cpu` from
    /// `victim`'s queue.
    fn take_from(&mut self, victim: usize, cpu: usize) -> Option<(ProcessId, usize)> {
        for l in (0..NPRIO).rev() {
            let pos = {
                let aff = &self.affinity;
                let bit = if cpu < 64 { 1u64 << cpu } else { 0 };
                self.rq[victim].q[l].iter().rposition(|e| aff.get(&e.0).map_or(true, |m| m & bit != 0))
            };
            if let Some(pos) = pos {
                return self.rq[victim].q[l].remove(pos).map(|e| (e.0, l));
            }
        }
        None
    }

    fn busiest_other(&self, cpu: usize) -> Option<(usize, usize)> {
        let online = self.online_mask();
        let mut best: Option<(usize, usize)> = None;
        for c in 0..NCPU {
            if c == cpu || online & (1u64 << c) == 0 {
                continue;
            }
            let len = self.rq[c].len();
            if len > 0 && best.map_or(true, |(_, bl)| len > bl) {
                best = Some((c, len));
            }
        }
        best
    }

    fn steal(&mut self, cpu: usize) -> Option<ProcessId> {
        // Try victims in decreasing queue length until one has a task we may run.
        let mut tried = 0u64;
        loop {
            let online = self.online_mask();
            let mut victim: Option<(usize, usize)> = None;
            for c in 0..NCPU {
                if c == cpu || online & (1u64 << c) == 0 || tried & (1u64 << c) != 0 {
                    continue;
                }
                let len = self.rq[c].len();
                if len > 0 && victim.map_or(true, |(_, bl)| len > bl) {
                    victim = Some((c, len));
                }
            }
            let (v, _) = victim?;
            tried |= 1u64 << v;
            if let Some((t, _)) = self.take_from(v, cpu) {
                self.stats[cpu].steals += 1;
                return Some(t);
            }
        }
    }

    /// Pull one task from a queue at least two longer than ours.
    fn balance_pull(&mut self, cpu: usize) {
        let mine = self.rq[cpu].len();
        if let Some((v, len)) = self.busiest_other(cpu) {
            if len >= mine + 2 {
                if let Some((t, l)) = self.take_from(v, cpu) {
                    self.rq[cpu].q[l].push_back((t, now_tick()));
                    self.stats[cpu].balance_pulls += 1;
                }
            }
        }
    }

    /// Per-CPU `(queued, running tid or 0, stats)` snapshot.
    pub fn cpu_snapshot(&self, cpu: usize) -> (usize, ProcessId, CpuSchedStats) {
        if cpu >= NCPU {
            return (0, 0, CpuSchedStats::default());
        }
        (self.rq[cpu].len(), self.current[cpu].unwrap_or(0), self.stats[cpu])
    }

    // ── Nice / priorities ────────────────────────────────────────────────────

    /// Nice value of task `tid` (0 if never set).
    pub fn nice_of(&self, tid: ProcessId) -> i8 {
        self.nice.get(&tid).copied().unwrap_or(0)
    }

    /// Set task `tid`'s nice value (clamped to -20..=19) and derived priority.
    /// A priority-inheritance boost above the new base is kept until released.
    pub fn set_nice(&mut self, tid: ProcessId, nice: i8) -> bool {
        let nice = nice.clamp(-20, 19);
        let prio = nice_to_priority(nice);
        let ok = {
            let mut pm = process::PROCESS_MANAGER.lock();
            match pm.get_process_mut(tid) {
                Some(p) if p.state != ProcessState::Terminated => {
                    let boosted = p.priority > p.base_priority;
                    p.base_priority = prio;
                    if !boosted || p.priority < prio {
                        p.priority = prio;
                    }
                    true
                }
                _ => false,
            }
        };
        if !ok {
            return false;
        }
        if nice == 0 {
            self.nice.remove(&tid);
        } else {
            self.nice.insert(tid, nice);
        }
        self.requeue_at_priority(tid);
        true
    }

    /// Mark the task running on THIS cpu, `tid`, Blocked (a wait queue owns it
    /// now) and take it off the CPU. See `waitq::commit`.
    pub fn block_task(&mut self, tid: ProcessId) {
        self.ready_remove(tid);
        self.clear_current_pid(tid);
        process::PROCESS_MANAGER.lock().set_state(tid, ProcessState::Blocked);
    }

    /// Forget per-task scheduler bookkeeping of a task that is gone.
    fn forget_task(&mut self, tid: ProcessId) {
        self.affinity.remove(&tid);
        self.last_cpu.remove(&tid);
        self.nice.remove(&tid);
    }

    pub fn block_current(&mut self) {
        let cpu = self.cpu();
        if let Some(pid) = self.vacate(cpu) {
            process::PROCESS_MANAGER.lock().set_state(pid, ProcessState::Blocked);
        }
    }

    pub fn wait_process_for_io(&mut self, pid: ProcessId, queue: &str) {
        self.ready_remove(pid);
        self.clear_current_pid(pid);
        process::PROCESS_MANAGER.lock().wait_for_io(pid, queue);
    }

    pub fn sleep_process_ticks(&mut self, pid: ProcessId, ticks: u64, now_tick: u64) {
        self.ready_remove(pid);
        self.clear_current_pid(pid);
        process::PROCESS_MANAGER
            .lock()
            .sleep_process(pid, now_tick.saturating_add(ticks));
    }

    pub fn wake_process(&mut self, pid: ProcessId) {
        let prio = {
            let mut pm = process::PROCESS_MANAGER.lock();
            match pm.get_process(pid) {
                Some(p) if (p.state == ProcessState::Blocked || p.state == ProcessState::Waiting) && !p.thread_exited => {
                    let prio = p.priority as usize;
                    pm.set_state(pid, ProcessState::Ready);
                    Some(prio)
                }
                _ => None,
            }
        };
        if let Some(prio) = prio {
            // Woken from a wait (event or timeout): it goes to the FRONT of its
            // level and may preempt a same-or-lower-priority task that has had
            // `WAKE_PREEMPT_MIN_NS` (sleeper responsiveness: input, I/O, timers).
            let cpu = self.choose_cpu(pid);
            self.rq[cpu].q[prio.min(NPRIO - 1)].push_front((pid, now_tick()));
            let me = self.cpu();
            if cpu != me && crate::kernel::smp::is_smp() && self.wants_preempt(cpu) {
                if crate::kernel::smp::kick_cpu(cpu) {
                    self.stats[me].kicks_sent += 1;
                }
            }
        }
    }

    /// Should `cpu` switch now to the head of its run queue? True when it is
    /// idle, or when the head's priority is at least the running task's and the
    /// running task has had `WAKE_PREEMPT_MIN_NS` (so wake bursts can't thrash).
    pub fn wants_preempt(&self, cpu: usize) -> bool {
        if cpu >= NCPU {
            return false;
        }
        let Some(head) = (0..NPRIO).rev().find(|&l| !self.rq[cpu].q[l].is_empty()) else {
            return false;
        };
        if self.current[cpu].is_none() {
            return true;
        }
        head as u8 >= self.current_prio[cpu]
            && crate::kernel::timer::now_ns().saturating_sub(self.dispatch_ns[cpu]) >= WAKE_PREEMPT_MIN_NS
    }

    /// `wants_preempt` for the calling CPU.
    pub fn wants_preempt_here(&self) -> bool {
        self.wants_preempt(self.cpu())
    }

    /// Wake a process parked in `msgrecv_timeout` because a message just arrived
    /// for it — sub-tick delivery latency instead of waiting for its retry tick.
    pub fn wake_msg_waiter(&mut self, pid: ProcessId) {
        let woke = process::PROCESS_MANAGER.lock().take_msg_waiter(pid);
        for t in woke {
            self.enqueue_ready(t);
        }
    }

    /// Wake a sleeping process early (targeted RPC handoff — see
    /// `ProcessManager::wake_sleeper`).
    pub fn wake_sleeper(&mut self, pid: ProcessId) {
        let woke = process::PROCESS_MANAGER.lock().wake_sleeper(pid);
        for t in woke {
            self.enqueue_ready(t);
        }
    }

    /// Park task `tid` on the SYS_RETRY path: it sleeps one tick (or until a
    /// targeted wakeup) and then re-runs its rewound syscall.
    pub fn retry_park(&mut self, tid: ProcessId, now_tick: u64) {
        if let Some(p) = process::PROCESS_MANAGER.lock().get_process_mut(tid) {
            p.retry_parked = true;
        }
        self.sleep_process_ticks(tid, 1, now_tick);
    }

    // ── Threads ──────────────────────────────────────────────────────────────

    /// Create a secondary thread of `leader` and make it runnable.
    pub fn create_thread(&mut self, leader: ProcessId, entry: u64, stack_ptr: u64, arg: u64) -> Result<ProcessId, &'static str> {
        let (cs, ss) = crate::kernel::usermode::user_selectors();
        let (tid, mask) = {
            let mut pm = process::PROCESS_MANAGER.lock();
            let tid = pm.create_thread(leader, entry, stack_ptr, arg, cs, ss)?;
            (tid, pm.get_process(tid).map_or(0, |p| p.cpu_mask))
        };
        crate::kernel::fpu::alloc_for(tid);
        if mask != 0 {
            self.affinity.insert(tid, mask);
        }
        self.enqueue_ready(tid);
        Ok(tid)
    }

    /// The calling thread `tid` exits with `code`. Returns `None` if it was the
    /// last live thread of its process — the caller must then terminate the
    /// whole process (`terminate_process_with_exit(tgid, code)`); otherwise the
    /// thread is detached here (a secondary thread becomes a joinable zombie; a
    /// leader is parked until its last thread exits) and `Some(tgid)` is returned.
    pub fn exit_thread(&mut self, tid: ProcessId, code: i32) -> Option<ProcessId> {
        let (leader, others) = {
            let pm = process::PROCESS_MANAGER.lock();
            let leader = pm.tgid_of(tid)?;
            let mut others: usize = pm.live_threads(leader).iter().filter(|t| **t != tid).count();
            if leader != tid {
                let leader_alive = pm
                    .get_process(leader)
                    .map_or(false, |p| p.state != ProcessState::Terminated && !p.thread_exited);
                if leader_alive {
                    others += 1;
                }
            }
            (leader, others)
        };
        if others == 0 {
            return None;
        }
        self.ready_remove(tid);
        self.clear_current_pid(tid);
        self.forget_task(tid);
        crate::kernel::waitq::forget(tid);
        if tid == leader {
            // Park the main thread: the process (pid, fds, address space…) lives
            // on until its last thread exits.
            let mut pm = process::PROCESS_MANAGER.lock();
            if let Some(p) = pm.get_process_mut(tid) {
                p.thread_exited = true;
                p.exit_code = code;
                p.state = ProcessState::Blocked;
            }
            pm.futex_cancel(tid);
            return Some(leader);
        }
        let woke = {
            let mut pm = process::PROCESS_MANAGER.lock();
            pm.terminate_thread(tid, code);
            pm.wake_joiners(tid)
        };
        crate::kernel::fpu::free(tid);
        for t in woke {
            self.enqueue_ready(t);
        }
        // Threads blocked in thread_join(tid) re-run the join and reap it.
        crate::kernel::waitq::wake_locked(self, crate::kernel::waitq::WaitKey::join(tid), usize::MAX);
        Some(leader)
    }

    /// Commit task `tid` (running on this CPU, already queued on a futex) to
    /// sleeping until `deadline` (tick; `u64::MAX` = no timeout). Returns false —
    /// without sleeping — if a `futex_wake` already dequeued it.
    pub fn futex_sleep(&mut self, tid: ProcessId, deadline: u64) -> bool {
        let slept = process::PROCESS_MANAGER.lock().futex_commit_sleep(tid, deadline);
        if slept {
            self.ready_remove(tid);
            self.clear_current_pid(tid);
        }
        slept
    }

    /// Wake up to `n` waiters of futex `key`; returns how many were woken.
    pub fn futex_wake(&mut self, key: (u64, u64), n: usize) -> usize {
        let (ready, count) = process::PROCESS_MANAGER.lock().futex_wake(key, n);
        for t in ready {
            self.enqueue_ready(t);
        }
        count
    }

    /// Re-queue `tid` at its (possibly changed) priority if it is on the run queue.
    fn requeue_at_priority(&mut self, tid: ProcessId) {
        let queued = self.rq.iter().any(|r| r.contains(tid));
        if queued {
            self.ready_remove(tid);
            self.enqueue_ready(tid);
        }
    }

    /// Priority inheritance: a waiter of priority `prio` blocks on a lock owned by
    /// `owner` — raise the owner to at least `prio` until it releases (wakes) the
    /// lock, so a lower-priority holder can't be starved by a medium-priority
    /// task while a high-priority one waits on it.
    pub fn pi_boost(&mut self, owner: ProcessId, prio: Priority) {
        let changed = {
            let mut pm = process::PROCESS_MANAGER.lock();
            match pm.get_process_mut(owner) {
                Some(p) if p.state != ProcessState::Terminated && p.priority < prio => {
                    p.priority = prio;
                    true
                }
                _ => false,
            }
        };
        if changed {
            self.requeue_at_priority(owner);
        }
    }

    /// Drop any priority-inheritance boost of `tid` (it just released a lock).
    pub fn pi_restore(&mut self, tid: ProcessId) {
        let changed = {
            let mut pm = process::PROCESS_MANAGER.lock();
            match pm.get_process_mut(tid) {
                Some(p) if p.priority != p.base_priority => {
                    p.priority = p.base_priority;
                    true
                }
                _ => false,
            }
        };
        if changed {
            self.requeue_at_priority(tid);
        }
    }

    /// Set task `tid`'s CPU-affinity mask (0 = any CPU).
    pub fn set_affinity(&mut self, tid: ProcessId, mask: u64) -> bool {
        {
            let mut pm = process::PROCESS_MANAGER.lock();
            match pm.get_process_mut(tid) {
                Some(p) if p.state != ProcessState::Terminated => p.cpu_mask = mask,
                _ => return false,
            }
        }
        if mask == 0 || mask == u64::MAX {
            self.affinity.remove(&tid);
        } else {
            self.affinity.insert(tid, mask);
        }
        // Queued on a CPU it may no longer use: move it to one it may.
        let cpu_of = (0..NCPU).find(|&c| self.rq[c].contains(tid));
        if let Some(c) = cpu_of {
            if !self.may_run_on(tid, c) {
                self.ready_remove(tid);
                self.enqueue_ready(tid);
            }
        }
        true
    }

    /// The task running on this CPU (thread id).
    pub fn current_tid(&self) -> Option<ProcessId> {
        let cpu = self.cpu();
        self.current[cpu]
    }

    /// `(tid, tgid)` of the task running on this CPU.
    pub fn current_task(&self) -> Option<(ProcessId, ProcessId)> {
        let cpu = self.cpu();
        self.current[cpu].map(|t| (t, self.current_tgid[cpu]))
    }

    pub fn wake_io_queue(&mut self, queue: &str, max_to_wake: usize) -> usize {
        let woke = process::PROCESS_MANAGER.lock().wake_io(queue, max_to_wake);
        for pid in &woke {
            self.enqueue_ready(*pid);
        }
        woke.len()
    }

    /// Charge one tick of CPU time to the task running on THIS cpu (APs; the
    /// BSP does it in `on_timer_tick`).
    pub fn charge_tick(&mut self) {
        if let Some(pid) = self.current[self.cpu()] {
            process::PROCESS_MANAGER.lock().add_cpu_tick(pid);
        }
    }

    pub fn on_timer_tick(&mut self, now_tick: u64) {
        // Wakeups deferred because their waker held this lock (see waitq).
        crate::kernel::waitq::drain_deferred(self);
        let cur = self.current[self.cpu()];
        // One PROCESS_MANAGER lock per tick: charge this tick's CPU time to the
        // running process (task-manager CPU%) AND run the wake scan together, so
        // the timer interrupt doesn't take the lock twice (extra contention).
        let woke = {
            let mut pm = process::PROCESS_MANAGER.lock();
            if let Some(pid) = cur {
                pm.add_cpu_tick(pid);
            }
            pm.on_timer_tick(now_tick)
        };
        for pid in &woke {
            self.enqueue_ready(*pid);
        }
    }

    pub fn terminate_current(&mut self) {
        let cpu = self.cpu();
        if let Some(pid) = self.vacate(cpu) {
            let _ = process::PROCESS_MANAGER.lock().terminate(pid, 0);
        }
    }

    pub fn terminate_oom_victim(&mut self) -> Option<ProcessId> {
        if let Some(pid) = self.current[self.cpu()].filter(|pid| *pid > 1) {
            if self.terminate_process_with_exit_notify(pid, -12, true) {
                return Some(pid);
            }
        }

        let candidate = {
            let pm = process::PROCESS_MANAGER.lock();
            pm.first_oom_kill_candidate()
        };

        if let Some(pid) = candidate {
            if self.terminate_process_with_exit_notify(pid, -12, true) {
                return Some(pid);
            }
        }

        None
    }

    pub fn reset_init_after_oom(&mut self) -> bool {
        self.ready_remove(1);
        self.clear_current_pid(1);
        if process::PROCESS_MANAGER.lock().reset_process_context(1) {
            self.enqueue_ready(1);
            true
        } else {
            false
        }
    }

    /// Phase 1 of termination — the scheduler-internal detach, done UNDER the
    /// SCHEDULER lock, for a whole thread group: `pid` may be any task of the
    /// process; every task (leader + secondary threads) is dropped from the run
    /// queue, cleared from whichever CPU runs it, and marked Terminated. Returns
    /// `(leader, remote_cpus)` if the process transitioned to Terminated (None for
    /// pid 0/1 or an already-dead process), where `remote_cpus` lists the OTHER
    /// CPUs that were executing one of its tasks — the address space must not be
    /// freed until each of them has switched off it (see `condemn_on_owner`). The
    /// subsystem cleanup (`on_process_exit`) + reap that MUST follow are run by
    /// the module-level `terminate_*` functions AFTER the lock is released — see
    /// [`terminate_and_cleanup`].
    fn detach_group(&mut self, pid: ProcessId, exit_code: i32) -> Option<(ProcessId, Vec<usize>)> {
        let (leader, threads) = {
            let pm = process::PROCESS_MANAGER.lock();
            let leader = pm.tgid_of(pid)?;
            (leader, pm.live_threads(leader))
        };
        if leader == 0 || leader == 1 {
            return None;
        }
        let this_cpu = crate::kernel::smp::cpu_index();
        let mut members: Vec<ProcessId> = Vec::with_capacity(threads.len() + 1);
        members.push(leader);
        members.extend(threads.iter().copied());
        // Refuse to kill twice before touching anything.
        if process::PROCESS_MANAGER
            .lock()
            .get_process(leader)
            .map_or(true, |p| p.state == ProcessState::Terminated)
        {
            return None;
        }
        let mut remote: Vec<usize> = Vec::new();
        for &m in &members {
            self.ready_remove(m);
            if let Some(c) = self.cpu_running(m) {
                if c != this_cpu && !remote.contains(&c) {
                    remote.push(c);
                }
            }
            self.clear_current_pid(m);
            self.forget_task(m);
            crate::kernel::waitq::forget(m);
        }
        let terminated = {
            let mut pm = process::PROCESS_MANAGER.lock();
            for &t in &threads {
                pm.terminate_thread(t, exit_code);
            }
            pm.terminate(leader, exit_code)
        };
        if !terminated {
            return None;
        }
        for &m in &members {
            crate::kernel::fpu::free(m);
        }
        crate::kernel::thread::THREAD_MANAGER.lock().terminate_process_threads(leader);
        Some((leader, remote))
    }

    /// Full termination performed entirely UNDER the SCHEDULER lock. Used ONLY by
    /// the OOM-recovery path (`terminate_oom_victim`), which holds the lock to make
    /// an atomic kill/reset/halt decision and therefore cannot release it. This is
    /// safe despite running `on_process_exit` under the lock because the cleanup
    /// chain honors the invariant that it never re-locks SCHEDULER (see
    /// `kernel::process_lifecycle::on_process_exit`). Every NON-emergency exit path
    /// uses the module-level `terminate_*` free functions instead, which release the
    /// lock around cleanup so a future cleanup hook can safely re-enter the
    /// scheduler.
    fn terminate_process_with_exit_notify(&mut self, pid: ProcessId, exit_code: i32, notify_services: bool) -> bool {
        // Mirror terminate_and_cleanup's cross-CPU safety (R1-M4c): if any task of
        // the victim is running on another CPU, detach it here but DEFER the
        // address-space free to the last such CPU (freeing it from here would UAF
        // while it still executes).
        match self.detach_group(pid, exit_code) {
            Some((leader, remote)) => {
                if remote.is_empty() {
                    crate::kernel::process_lifecycle::on_process_exit(leader, exit_code, notify_services);
                    self.finish_exit(leader);
                } else {
                    defer_teardown(leader, exit_code, &remote);
                }
                true
            }
            None => false,
        }
    }

    /// Final step of every termination path, after `on_process_exit` has run:
    /// mark the PCB's cleanup complete (it is now a reapable zombie), reap the
    /// zombies nobody will wait for, and wake the parent if it is blocked in
    /// `wait()`. The zombie itself lingers until its parent waits (B-2).
    pub fn finish_exit(&mut self, pid: ProcessId) {
        let (parent, threads) = {
            let mut pm = process::PROCESS_MANAGER.lock();
            pm.mark_cleanup_done(pid);
            // Secondary-thread PCBs (incl. unjoined zombies) die with the process;
            // only the leader lingers as the zombie its parent `wait()`s for.
            let threads = pm.remove_group_threads(pid);
            (pm.parent_of(pid), threads)
        };
        for t in threads {
            crate::kernel::fpu::free(t);
            self.forget_task(t);
            crate::kernel::waitq::forget(t);
        }
        self.forget_task(pid);
        self.reap_orphan_zombies();
        if let Some(pp) = parent {
            let woke = process::PROCESS_MANAGER.lock().take_child_waiter(pp);
            for t in woke {
                self.enqueue_ready(t);
            }
            // Threads of the parent blocked in wait() re-run it and reap.
            crate::kernel::waitq::wake_locked(self, crate::kernel::waitq::WaitKey::child(pp), usize::MAX);
        }
    }

    /// Reap every zombie that no live parent will `wait()` for, plus the oldest
    /// beyond the `MAX_ZOMBIES` cap (see `ProcessManager::reap_orphan_zombies`).
    /// Returns the number of processes cleared.
    pub fn reap_orphan_zombies(&mut self) -> usize {
        let reaped = process::PROCESS_MANAGER.lock().reap_orphan_zombies();
        let count = reaped.len();
        for (pid, exit_code) in reaped {
            crate::serial_println!("[proc] reaped zombie: pid={} status={}", pid, exit_code);
        }
        count
    }

    pub fn reset_process(&mut self, pid: ProcessId) -> bool {
        self.ready_remove(pid);
        self.clear_current_pid(pid);
        if process::PROCESS_MANAGER.lock().reset_process_context(pid) {
            self.enqueue_ready(pid);
            true
        } else {
            false
        }
    }

    pub fn current(&self) -> Option<Process> {
        if let Some(pid) = self.current[self.cpu()] {
            return process::PROCESS_MANAGER.lock().get_process(pid).cloned();
        }
        None
    }

    /// The PROCESS (thread-group id) running on this CPU — what every
    /// pid-keyed consumer wants. See `current_tid` for the thread.
    pub fn current_pid(&self) -> Option<ProcessId> {
        let cpu = self.cpu();
        self.current[cpu].map(|_| self.current_tgid[cpu])
    }

    pub fn ready_count(&self) -> usize {
        self.ready_len()
    }

    pub fn list_processes(&self) -> Vec<Process> {
        process::PROCESS_MANAGER.lock().list_processes()
    }

    pub fn get_process(&self, pid: ProcessId) -> Option<Process> {
        process::PROCESS_MANAGER.lock().get_process(pid).cloned()
    }

    /// Read a process's saved CPU context without cloning the whole PCB.
    ///
    /// `CpuContext` is `Copy`, so this avoids the per-dispatch `String`/`Vec`
    /// heap churn that occurs when cloning an entire `Process` just to read a
    /// handful of integer registers in the scheduler hot path.
    pub fn cpu_context(&self, pid: ProcessId) -> Option<CpuContext> {
        process::PROCESS_MANAGER
            .lock()
            .get_process(pid)
            .map(|p| p.cpu_context)
    }

    pub fn reap_child(&mut self, parent_pid: ProcessId, target_pid: Option<ProcessId>) -> Option<(ProcessId, i32)> {
        process::PROCESS_MANAGER.lock().reap_child(parent_pid, target_pid)
    }
}

/// The scheduler. Interrupt handlers take it too (`irq_shared`), so it must be
/// taken with interrupts disabled.
pub static SCHEDULER: TrackedMutex<Scheduler> = TrackedMutex::new("SCHEDULER", true, Scheduler::new());

// ── Deferred cross-CPU kill (R1-M4c) ──────────────────────────────────────────
//
// A process must never be freed while one of its tasks is *executing* on another
// CPU (use-after-free). When `terminate_*` is asked to kill a process with tasks
// `current` on OTHER CPUs, we detach it but don't free it; instead we condemn it on
// each of those CPUs. Each one's timer, at its next safe ring-3 preemption point,
// switches off the dying address space (if it is still on it) and decrements the
// leader's `exit_pending_cpus`; the LAST one runs the teardown and reschedules.
// Each CPU has a few request slots (a CPU can be condemned for several processes
// before its next tick). Encoding: low 32 bits = leader pid (0 ⇒ empty), high 32
// bits = exit code.
use core::sync::atomic::{AtomicU64, Ordering};
const KILL_SLOTS: usize = 8;
static CPU_KILL_REQ: [[AtomicU64; KILL_SLOTS]; NCPU] =
    [const { [const { AtomicU64::new(0) }; KILL_SLOTS] }; NCPU];

fn encode_kill(pid: ProcessId, code: i32) -> u64 {
    (pid as u32 as u64) | ((code as u32 as u64) << 32)
}

/// Condemn process `pid` (a task of which is running on logical CPU `owner`) to
/// be switched off — and, if `owner` is the last such CPU, torn down — there.
pub fn condemn_on_owner(owner: usize, pid: ProcessId, exit_code: i32) {
    if owner >= NCPU {
        return;
    }
    let v = encode_kill(pid, exit_code);
    for slot in CPU_KILL_REQ[owner].iter() {
        if slot.compare_exchange(0, v, Ordering::SeqCst, Ordering::SeqCst).is_ok() {
            return;
        }
    }
    // All slots busy (pathological): overwrite slot 0 rather than drop silently.
    crate::serial_println!("[sched] WARN: cpu{} kill-request slots full", owner);
    CPU_KILL_REQ[owner][0].store(v, Ordering::SeqCst);
}

/// Record that `leader`'s teardown waits on `remote` CPUs, and condemn it there.
fn defer_teardown(leader: ProcessId, exit_code: i32, remote: &[usize]) {
    if let Some(p) = process::PROCESS_MANAGER.lock().get_process_mut(leader) {
        p.exit_pending_cpus = remote.len() as u32;
    }
    for &c in remote {
        condemn_on_owner(c, leader, exit_code);
    }
}

/// Consume one of this CPU's pending kill requests, if any → (pid, exit_code).
pub fn take_kill_request() -> Option<(ProcessId, i32)> {
    let cpu = crate::kernel::smp::cpu_index();
    if cpu >= NCPU {
        return None;
    }
    for slot in CPU_KILL_REQ[cpu].iter() {
        let v = slot.swap(0, Ordering::SeqCst);
        let pid = (v & 0xFFFF_FFFF) as ProcessId;
        if pid != 0 {
            return Some((pid, (v >> 32) as u32 as i32));
        }
    }
    None
}

/// Drain this CPU's kill requests (call at a ring-3 preemption point, with the
/// interrupted user frame NOT yet resumed). Returns true if this CPU was running
/// on one of the condemned address spaces — it has been switched to the kernel
/// address space and the caller must dispatch something else (noreturn) instead
/// of resuming the interrupted frame.
pub fn process_kill_requests() -> bool {
    let mut must_redispatch = false;
    while let Some((leader, code)) = take_kill_request() {
        let pml4 = x86_64::instructions::interrupts::without_interrupts(|| {
            process::PROCESS_MANAGER.lock().get_process(leader).map_or(0, |p| p.page_table_phys)
        });
        let cr3 = x86_64::registers::control::Cr3::read().0.start_address().as_u64();
        if pml4 != 0 && cr3 == pml4 {
            must_redispatch = true;
            crate::kernel::memory::switch_to_kernel_address_space();
        }
        finish_condemned_local(leader, code);
    }
    must_redispatch
}

pub fn init() {
    x86_64::instructions::interrupts::without_interrupts(|| {
        process::init();
        let mut scheduler = SCHEDULER.lock();
        for r in scheduler.rq.iter_mut() {
            for q in r.q.iter_mut() {
                q.clear();
            }
        }
        scheduler.current = [None; NCPU];
    });
}

pub fn idle_loop() -> ! {
    // Interrupts MUST be enabled here: the timer IRQ is what advances the
    // scheduler and dispatches Ring-3 processes (and the keyboard IRQ drives the
    // shell). Without this the CPU halts forever and nothing user-space runs.
    x86_64::instructions::interrupts::enable();
    loop {
        x86_64::instructions::hlt();
    }
}

pub fn spawn(name: &str, priority: Priority) -> ProcessId {
    x86_64::instructions::interrupts::without_interrupts(|| {
        SCHEDULER.lock().create_process(String::from(name), priority)
    })
}

/// Admit a fully-constructed process (address space installed) to the run queue.
/// Called by the ELF loader once a new process is genuinely runnable.
pub fn admit_process(pid: ProcessId) {
    x86_64::instructions::interrupts::without_interrupts(|| {
        SCHEDULER.lock().admit(pid);
    });
}

/// Terminate a process and release ALL its resources — the single entry point for
/// every non-emergency exit (`exit`, `kill`, fault, sandbox/seccomp kill, failed
/// `exec`, shell, service stop).
///
/// The fix for the old self-deadlock hazard: the scheduler-internal detach runs
/// under the SCHEDULER lock, then the lock is RELEASED before the per-process
/// subsystem cleanup (`on_process_exit`) and the zombie reap, so a cleanup hook may
/// safely re-enter the scheduler. The whole sequence runs with interrupts disabled
/// so the dying process — already removed from the run queue by the detach — cannot
/// be preempted mid-cleanup (the scheduler would never resume it, stranding the
/// teardown). Callers MUST NOT hold the SCHEDULER lock when calling these.
fn terminate_and_cleanup(pid: ProcessId, exit_code: i32, notify_services: bool) -> bool {
    x86_64::instructions::interrupts::without_interrupts(|| {
        // Detach the whole thread group under one SCHEDULER lock. If any of its
        // tasks is RUNNING on another CPU, DEFER the address-space free to those
        // CPUs — the last of them must switch off the dying CR3 itself before the
        // frames are reclaimed (R1-M4c). Otherwise tear it down locally now.
        let detached = SCHEDULER.lock().detach_group(pid, exit_code);
        match detached {
            Some((leader, remote)) => {
                if remote.is_empty() {
                    crate::kernel::process_lifecycle::on_process_exit(leader, exit_code, notify_services);
                    SCHEDULER.lock().finish_exit(leader);
                } else {
                    defer_teardown(leader, exit_code, &remote);
                }
                true
            }
            None => false,
        }
    })
}

/// One condemned CPU has switched off `pid`'s address space. The last one runs the
/// deferred teardown (its detach already ran on the killer CPU): frees the address
/// space (CR3-switch happens inside only if this CPU is on that AS) and reaps.
/// Called from the timer path.
pub fn finish_condemned_local(pid: ProcessId, exit_code: i32) {
    x86_64::instructions::interrupts::without_interrupts(|| {
        let last = {
            let mut pm = process::PROCESS_MANAGER.lock();
            match pm.get_process_mut(pid) {
                Some(p) => {
                    p.exit_pending_cpus = p.exit_pending_cpus.saturating_sub(1);
                    p.exit_pending_cpus == 0 && !p.cleanup_done
                }
                None => false,
            }
        };
        if last {
            crate::kernel::process_lifecycle::on_process_exit(pid, exit_code, true);
            SCHEDULER.lock().finish_exit(pid);
        }
    });
}

/// Terminate a process with an explicit exit code (notifies the service daemon).
pub fn terminate_process_with_exit(pid: ProcessId, exit_code: i32) -> bool {
    terminate_and_cleanup(pid, exit_code, true)
}

/// Terminate a process the service daemon is stopping — does NOT notify the daemon
/// (avoids re-entering its restart logic).
pub fn terminate_service_process(pid: ProcessId, exit_code: i32) -> bool {
    terminate_and_cleanup(pid, exit_code, false)
}

/// Terminate a process with exit code 0.
pub fn terminate_process(pid: ProcessId) -> bool {
    terminate_and_cleanup(pid, 0, true)
}

pub fn schedule() -> Option<Process> {
    x86_64::instructions::interrupts::without_interrupts(|| SCHEDULER.lock().schedule())
}

pub fn on_timer_tick(now_tick: u64) {
    x86_64::instructions::interrupts::without_interrupts(|| {
        SCHEDULER.lock().on_timer_tick(now_tick);
    });
}

pub fn wait_process_for_io(pid: ProcessId, queue: &str) {
    x86_64::instructions::interrupts::without_interrupts(|| {
        SCHEDULER.lock().wait_process_for_io(pid, queue);
    });
}

pub fn wake_io_queue(queue: &str, max_to_wake: usize) -> usize {
    x86_64::instructions::interrupts::without_interrupts(|| {
        SCHEDULER.lock().wake_io_queue(queue, max_to_wake)
    })
}

pub fn sleep_process_ticks(pid: ProcessId, ticks: u64, now_tick: u64) {
    x86_64::instructions::interrupts::without_interrupts(|| {
        SCHEDULER.lock().sleep_process_ticks(pid, ticks, now_tick);
    });
}

pub fn wake_msg_waiter(pid: ProcessId) {
    x86_64::instructions::interrupts::without_interrupts(|| {
        SCHEDULER.lock().wake_msg_waiter(pid);
    });
}

/// Wake a sleeping process early (targeted RPC handoff). Safe from a syscall
/// handler; takes SCHEDULER + PROCESS_MANAGER, so the caller must hold neither.
pub fn wake_sleeper(pid: ProcessId) {
    x86_64::instructions::interrupts::without_interrupts(|| {
        SCHEDULER.lock().wake_sleeper(pid);
    });
}

// ── Soft-signal escalation (SIGTERM → SIGKILL) ────────────────────────────────
//
// `kill(pid, SIGTERM)` only sets a pending bit (polled with `sig_pending()`) and
// arms a deadline `SIG_ESCALATE_TICKS` out. If the target hasn't acknowledged the
// signal by then, it is killed with exit code -<sig>. The deadlines are checked
// from the syscall exit path (`drive_signal_escalations`) — any process's syscall
// drives it, and the GUI services syscall every tick — gated by one atomic so the
// common case (nothing armed / not yet due) costs a single load.

/// Grace period between a soft signal and its escalation to a kill (5 s @ 100 Hz).
pub const SIG_ESCALATE_TICKS: u64 = 500;

/// Earliest armed escalation deadline (tick), or 0 when none is armed.
static NEXT_SIG_DEADLINE: AtomicU64 = AtomicU64::new(0);

/// Lower the global earliest-deadline hint to `deadline` (if earlier / unset).
pub fn note_sig_deadline(deadline: u64) {
    let mut cur = NEXT_SIG_DEADLINE.load(Ordering::SeqCst);
    while cur == 0 || deadline < cur {
        match NEXT_SIG_DEADLINE.compare_exchange(cur, deadline, Ordering::SeqCst, Ordering::SeqCst) {
            Ok(_) => break,
            Err(v) => cur = v,
        }
    }
}

/// Kill every process whose soft-signal grace period has expired. Callers must
/// hold neither SCHEDULER nor PROCESS_MANAGER (termination takes both).
pub fn drive_signal_escalations() {
    let next = NEXT_SIG_DEADLINE.load(Ordering::SeqCst);
    let now = crate::kernel::interrupts::get_ticks();
    if next == 0 || now < next {
        return;
    }
    // Claim the scan (another CPU may be racing us); re-arm from the rescan.
    if NEXT_SIG_DEADLINE.compare_exchange(next, 0, Ordering::SeqCst, Ordering::SeqCst).is_err() {
        return;
    }
    let (due, rest) = x86_64::instructions::interrupts::without_interrupts(|| {
        process::PROCESS_MANAGER.lock().take_due_sig_escalations(now)
    });
    if rest != 0 {
        note_sig_deadline(rest);
    }
    for (pid, sig) in due {
        crate::serial_println!("[signal] pid={} ignored signal {}: escalating to kill", pid, sig);
        terminate_process_with_exit(pid, -(sig as i32));
    }
}

/// Charge one tick to the task on THIS cpu (AP timer path).
pub fn charge_tick() {
    x86_64::instructions::interrupts::without_interrupts(|| {
        SCHEDULER.lock().charge_tick();
    });
}

/// Heartbeat diagnostics: per-CPU run-queue state, wait-queue / timer-heap /
/// IRQ-routing counters. Uses `try_lock` (never blocks the timer).
pub fn heartbeat_report() {
    let ncpu = crate::kernel::smp::cpu_count().max(1) as usize;
    if let Some(s) = SCHEDULER.try_lock() {
        let mut line = alloc::string::String::from("[sched] per-cpu (queued/running dispatch steal pull migr aged kick):");
        for c in 0..ncpu.min(NCPU) {
            let (q, run, st) = s.cpu_snapshot(c);
            use core::fmt::Write;
            let _ = write!(
                line,
                " c{}={}/{} d{} s{} p{} m{} a{} k{}",
                c, q, run, st.dispatches, st.steals, st.balance_pulls, st.migrations, st.aged_picks,
                crate::kernel::smp::kicks_received(c)
            );
        }
        drop(s);
        crate::serial_println!("{}", line);
    }
    let (blocks, wakes, timeouts, early, waiting) = crate::kernel::waitq::stats();
    let (fired, kicks, pending, late_avg, late_max) = crate::kernel::timer::stats();
    crate::serial_println!(
        "[waitq] blocks={} wakes={} timeouts={} early={} waiting={}; [timer] fired={} late avg/max={}/{} us kick-irqs={} pending={} now_ns={}",
        blocks, wakes, timeouts, early, waiting, fired, late_avg / 1000, late_max / 1000, kicks, pending,
        crate::kernel::timer::now_ns()
    );
    if crate::kernel::ioapic::enabled() {
        let c = crate::kernel::ioapic::line_counts();
        crate::serial_println!(
            "[ioapic] irq counts: 0={} 1={} 11={} 12={} 14={} 15={}",
            c[0], c[1], c[11], c[12], c[14], c[15]
        );
    }
}
