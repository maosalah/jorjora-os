//! Seccomp – Syscall Filtering
//!
//! Each process/thread can install a seccomp policy that restricts which
//! system calls it may issue.  This mirrors the Linux seccomp(2) interface
//! using a simple allow/deny/kill policy.
//!
//! The syscall dispatcher (`syscall.rs`) calls `check()` before executing
//! any syscall from a user process.

use alloc::collections::BTreeMap;
use spin::Mutex;
use lazy_static::lazy_static;

use super::scheduler::ProcessId;

// ============================================================
// Policy actions
// ============================================================

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Action {
    /// Allow the syscall
    Allow,
    /// Return EPERM without executing
    Deny,
    /// Terminate the process with SIGKILL
    Kill,
    /// Log the syscall but allow it (audit mode)
    Audit,
    /// Trap into a dedicated audit thread (not yet implemented – treated as Audit)
    Trap,
}

// ============================================================
// Rule
// ============================================================

#[derive(Debug, Clone)]
pub struct Rule {
    /// Syscall number this rule applies to (None = wildcard / default)
    pub syscall: Option<u64>,
    /// Action to take
    pub action: Action,
}

// ============================================================
// Filter
// ============================================================

#[derive(Debug, Clone)]
pub struct Filter {
    /// Default action when no specific rule matches
    pub default_action: Action,
    /// Per-syscall rules (syscall_nr → action)
    pub rules: BTreeMap<u64, Action>,
}

impl Filter {
    /// Create an allow-all filter (no restrictions)
    pub fn allow_all() -> Self {
        Filter {
            default_action: Action::Allow,
            rules: BTreeMap::new(),
        }
    }

    /// Create a deny-all filter (whitelist mode)
    pub fn deny_all() -> Self {
        Filter {
            default_action: Action::Deny,
            rules: BTreeMap::new(),
        }
    }

    /// Add a per-syscall override
    pub fn add_rule(&mut self, syscall_nr: u64, action: Action) {
        self.rules.insert(syscall_nr, action);
    }

    /// Allow a set of syscalls (used in deny-all mode to build a whitelist)
    pub fn allow(&mut self, syscalls: &[u64]) {
        for &nr in syscalls {
            self.rules.insert(nr, Action::Allow);
        }
    }

    /// Deny a set of syscalls (used in allow-all mode to build a blacklist)
    pub fn deny(&mut self, syscalls: &[u64]) {
        for &nr in syscalls {
            self.rules.insert(nr, Action::Deny);
        }
    }

    /// Evaluate the filter for a given syscall number
    pub fn evaluate(&self, syscall_nr: u64) -> Action {
        self.rules.get(&syscall_nr)
            .copied()
            .unwrap_or(self.default_action)
    }
}

// ============================================================
// Global filter registry (PID → Filter)
// ============================================================

lazy_static! {
    static ref FILTERS: Mutex<BTreeMap<ProcessId, Filter>> = Mutex::new(BTreeMap::new());
}

// ============================================================
// Public API
// ============================================================

/// Install a seccomp filter for the given process.
/// Replaces any existing filter.
pub fn install(pid: ProcessId, filter: Filter) {
    FILTERS.lock().insert(pid, filter);
    crate::serial_println!("[seccomp] filter installed for PID {}", pid);
}

/// Remove the filter for a process (called when it exits).
pub fn remove(pid: ProcessId) {
    FILTERS.lock().remove(&pid);
}

/// Check whether syscall `nr` is allowed for process `pid`.
/// Returns `true` if the call may proceed, `false` if it should be blocked.
/// Side effects: may terminate the process if the action is `Kill`.
pub fn check(pid: ProcessId, syscall_nr: u64) -> bool {
    let action = {
        let filters = FILTERS.lock();
        filters.get(&pid)
            .map(|f| f.evaluate(syscall_nr))
            .unwrap_or(Action::Allow)
    };

    match action {
        Action::Allow => true,
        Action::Audit | Action::Trap => {
            crate::serial_println!("[seccomp] AUDIT pid={} syscall={}", pid, syscall_nr);
            true
        }
        Action::Deny => {
            crate::serial_println!("[seccomp] DENIED pid={} syscall={}", pid, syscall_nr);
            false
        }
        Action::Kill => {
            crate::serial_println!("[seccomp] KILL pid={} syscall={}", pid, syscall_nr);
            // Terminate the process (takes the SCHEDULER lock itself; must not be
            // called while holding it).
            crate::kernel::scheduler::terminate_process(pid);
            false
        }
    }
}

// ============================================================
// Predefined profiles
// ============================================================

/// Minimal sandbox profile: allow only basic I/O and process management.
pub fn minimal_profile() -> Filter {
    use super::syscall::SyscallNumber as S;
    let mut f = Filter::deny_all();
    f.allow(&[
        S::Exit as u64,
        S::GetPid as u64,
        S::Read as u64,
        S::Write as u64,
        S::Yield as u64,
        S::GetTime as u64,
        S::Uname as u64,
    ]);
    f
}

/// Strict network-disabled profile
pub fn no_network_profile() -> Filter {
    use super::syscall::SyscallNumber as S;
    let mut f = Filter::allow_all();
    f.deny(&[
        S::Socket as u64,
        S::Bind as u64,
        S::Listen as u64,
        S::Accept as u64,
        S::Connect as u64,
    ]);
    f
}

/// Filesystem read-only profile
pub fn readonly_fs_profile() -> Filter {
    use super::syscall::SyscallNumber as S;
    let mut f = Filter::allow_all();
    f.deny(&[
        S::Write as u64,
        S::Mkdir as u64,
        S::Rmdir as u64,
        S::Unlink as u64,
        S::Chmod as u64,
        S::Chown as u64,
    ]);
    f
}
