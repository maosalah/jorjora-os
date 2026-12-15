//! Process Sandboxing
//!
//! Combines seccomp, capability restriction, filesystem namespacing, and
//! resource limits to create isolated execution environments (sandboxes).
//! Each sandbox wraps a process and enforces its policy.

use alloc::string::String;
use alloc::vec::Vec;
use alloc::collections::BTreeMap;
use spin::Mutex;
use lazy_static::lazy_static;

use super::scheduler::ProcessId;
use super::seccomp::{self, Filter, Action};
use super::security::{Capability, SECURITY};

// ============================================================
// Resource Limits (rlimit-style)
// ============================================================

#[derive(Debug, Clone)]
pub struct ResourceLimits {
    /// Maximum number of open files
    pub max_open_files: u32,
    /// Maximum virtual memory in bytes
    pub max_memory: u64,
    /// Maximum CPU time in timer ticks
    pub max_cpu_ticks: u64,
    /// Maximum file size that can be created (bytes)
    pub max_file_size: u64,
    /// Maximum number of child processes
    pub max_children: u32,
}

impl ResourceLimits {
    pub fn unlimited() -> Self {
        ResourceLimits {
            max_open_files: 65535,
            max_memory: u64::MAX,
            max_cpu_ticks: u64::MAX,
            max_file_size: u64::MAX,
            max_children: 4096,
        }
    }

    pub fn strict() -> Self {
        ResourceLimits {
            max_open_files: 16,
            max_memory: 32 * 1024 * 1024, // 32 MiB
            max_cpu_ticks: 10_000,
            max_file_size: 1024 * 1024, // 1 MiB
            max_children: 4,
        }
    }
}

// ============================================================
// Filesystem namespace (path whitelist)
// ============================================================

#[derive(Debug, Clone)]
pub struct FsNamespace {
    /// Absolute paths the sandbox may read
    pub readable_paths:  Vec<String>,
    /// Absolute paths the sandbox may write
    pub writable_paths:  Vec<String>,
    /// The sandbox's root (chroot-like)
    pub chroot:          Option<String>,
}

impl FsNamespace {
    pub fn full_access() -> Self {
        FsNamespace {
            readable_paths: Vec::new(), // empty = all allowed
            writable_paths: Vec::new(),
            chroot: None,
        }
    }

    pub fn read_only_root() -> Self {
        FsNamespace {
            readable_paths: alloc::vec![String::from("/")],
            writable_paths: alloc::vec![String::from("/tmp")],
            chroot: None,
        }
    }

    /// Check whether `path` is accessible with the given mode
    pub fn check_path(&self, path: &str, write: bool) -> bool {
        // If chroot is set, path must be under it
        if let Some(ref root) = self.chroot {
            if !path.starts_with(root.as_str()) {
                return false;
            }
        }

        if write {
            if self.writable_paths.is_empty() { return true; } // all allowed
            return self.writable_paths.iter().any(|p| path.starts_with(p.as_str()));
        } else {
            if self.readable_paths.is_empty() { return true; }
            return self.readable_paths.iter().any(|p| path.starts_with(p.as_str()));
        }
    }
}

// ============================================================
// Sandbox descriptor
// ============================================================

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SandboxLevel {
    /// No restrictions (trusted process)
    None,
    /// Auditing only (log violations)
    Audit,
    /// Restricted: limited syscalls, rlimits enforced
    Restricted,
    /// Strict: minimal syscalls, chroot, capability drop
    Strict,
}

#[derive(Debug, Clone)]
pub struct Sandbox {
    pub pid:    ProcessId,
    pub level:  SandboxLevel,
    pub limits: ResourceLimits,
    pub fs_ns:  FsNamespace,
    /// The process's consumed CPU ticks (`Process::cpu_ticks`) when the sandbox
    /// was installed; the budget counts only CPU time used after confinement.
    pub start_cpu_ticks: u64,
}

impl Sandbox {
    fn new(pid: ProcessId, level: SandboxLevel) -> Self {
        let ticks = cpu_ticks_of(pid);
        let (limits, fs_ns) = match level {
            SandboxLevel::None | SandboxLevel::Audit => {
                (ResourceLimits::unlimited(), FsNamespace::full_access())
            }
            SandboxLevel::Restricted => {
                (ResourceLimits::unlimited(), FsNamespace::read_only_root())
            }
            SandboxLevel::Strict => {
                (ResourceLimits::strict(), FsNamespace::read_only_root())
            }
        };
        Sandbox { pid, level, limits, fs_ns, start_cpu_ticks: ticks }
    }
}

// ============================================================
// Global sandbox registry
// ============================================================

lazy_static! {
    static ref SANDBOXES: Mutex<BTreeMap<ProcessId, Sandbox>> = Mutex::new(BTreeMap::new());
}

// ============================================================
// Public API
// ============================================================

/// Create and install a sandbox for `pid` at the given `level`.
pub fn create(pid: ProcessId, level: SandboxLevel) {
    let sandbox = Sandbox::new(pid, level);

    // Install matching seccomp profile
    let filter = match level {
        SandboxLevel::None => Filter::allow_all(),
        SandboxLevel::Audit => {
            let mut f = Filter::allow_all();
            // Audit all calls
            f.default_action = Action::Audit;
            f
        }
        SandboxLevel::Restricted => seccomp::no_network_profile(),
        SandboxLevel::Strict     => seccomp::minimal_profile(),
    };
    seccomp::install(pid, filter);

    // Drop capabilities for restricted/strict modes. A confined process keeps
    // only what it needs (read + exec + memory + IPC); everything that can
    // affect other processes, mutate the filesystem, touch hardware, or change
    // system state is revoked so the sandbox is a real privilege boundary, not
    // just a path filter.
    let drop_mask = match level {
        SandboxLevel::Strict => {
            // Strict: keep FS_READ, FS_EXEC, MEM_*, IPC_*. Drop the rest.
            Capability::HW_IO_PORT | Capability::HW_INTERRUPT | Capability::HW_DMA
                | Capability::PROC_PTRACE | Capability::PROC_CREATE | Capability::PROC_KILL
                | Capability::PROC_SIGNAL
                | Capability::FS_WRITE | Capability::FS_CREATE | Capability::FS_DELETE
                | Capability::FS_MOUNT | Capability::FS_CHOWN
                | Capability::SYS_SHUTDOWN | Capability::SYS_SET_TIME
                | Capability::SYS_MODULE | Capability::SYS_SETUID | Capability::SYS_AUDIT
        }
        SandboxLevel::Restricted => {
            // Restricted: drop hardware, ptrace, mount, module, setuid, shutdown.
            Capability::HW_IO_PORT | Capability::HW_INTERRUPT | Capability::HW_DMA
                | Capability::PROC_PTRACE | Capability::FS_MOUNT
                | Capability::SYS_SHUTDOWN | Capability::SYS_SET_TIME
                | Capability::SYS_MODULE | Capability::SYS_SETUID
        }
        SandboxLevel::None | SandboxLevel::Audit => 0,
    };
    if drop_mask != 0 {
        let mut sec = SECURITY.write();
        if let Some(ctx) = sec.get_context_mut(pid) {
            // Also clear the privileged flag so dropped caps can't be bypassed.
            ctx.privileged = false;
            ctx.capabilities = ctx.capabilities.revoke(drop_mask);
        }
    }

    crate::serial_println!("[sandbox] PID {} → {:?}", pid, level);
    SANDBOXES.lock().insert(pid, sandbox);
}

/// Remove sandbox when process exits
pub fn destroy(pid: ProcessId) {
    SANDBOXES.lock().remove(&pid);
    seccomp::remove(pid);
}

/// Number of processes with an active sandbox (diagnostics).
pub fn count() -> usize {
    SANDBOXES.lock().len()
}

/// Check filesystem path access for `pid`
pub fn check_path(pid: ProcessId, path: &str, write: bool) -> bool {
    let sandboxes = SANDBOXES.lock();
    match sandboxes.get(&pid) {
        None => true, // no sandbox = unrestricted
        Some(s) if s.level == SandboxLevel::None => true,
        Some(s) => s.fs_ns.check_path(path, write),
    }
}

/// CPU time (timer ticks during which it was the running process) consumed so far
/// by `pid`, as charged by `Scheduler::on_timer_tick`.
fn cpu_ticks_of(pid: ProcessId) -> u64 {
    crate::kernel::process::PROCESS_MANAGER
        .lock()
        .get_process(pid)
        .map_or(0, |p| p.cpu_ticks)
}

/// Check if a process has exceeded its CPU time limit. The budget is measured in
/// CPU ticks actually consumed since the sandbox was installed (B-5) — not wall-
/// clock time, so a sandboxed process that mostly sleeps or blocks isn't killed.
pub fn check_cpu_limit(pid: ProcessId) -> bool {
    // Read the budget, then RELEASE the sandbox lock before taking the process
    // table lock (never hold both). Unsandboxed processes skip the PCB lookup.
    let (start, max) = match SANDBOXES.lock().get(&pid) {
        Some(s) if s.limits.max_cpu_ticks != u64::MAX => (s.start_cpu_ticks, s.limits.max_cpu_ticks),
        _ => return true,
    };
    let used = cpu_ticks_of(pid).saturating_sub(start);
    if used > max {
        crate::serial_println!("[sandbox] PID {} exceeded CPU limit ({} ticks)", pid, used);
        return false;
    }
    true
}

/// Return current sandbox level for a process
pub fn level(pid: ProcessId) -> SandboxLevel {
    SANDBOXES.lock()
        .get(&pid)
        .map(|s| s.level)
        .unwrap_or(SandboxLevel::None)
}

/// The sandbox memory ceiling for `pid` in bytes (`u64::MAX` when unsandboxed).
/// Enforced by the memory subsystem as both the RSS and the virtual-size cap.
/// Uses `try_lock` so the page-fault path can never deadlock on it.
pub fn max_memory(pid: ProcessId) -> u64 {
    SANDBOXES
        .try_lock()
        .and_then(|s| s.get(&pid).map(|s| s.limits.max_memory))
        .unwrap_or(u64::MAX)
}

/// List all sandboxed processes
pub fn list() -> Vec<(ProcessId, SandboxLevel)> {
    SANDBOXES.lock()
        .iter()
        .map(|(&pid, s)| (pid, s.level))
        .collect()
}
