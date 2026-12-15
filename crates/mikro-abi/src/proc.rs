//! Process / session boundary types: `ProcInfo`, `SessionInfo`.

use crate::static_assert_size;

/// One process-table entry returned by `procinfo` (64 bytes on the wire).
#[repr(C)]
#[derive(Debug, Clone, Copy)]
pub struct ProcInfo {
    pub pid: u64,
    pub ppid: u64,
    pub state: u32,
    pub priority: u32,
    pub uid: u32,
    pub exit_code: i32,
    pub name: [u8; 32],
    /// Resource accounting for the task manager. `cpu_ticks` is a monotonic
    /// run-tick counter (the GUI samples it as a delta over total uptime ticks for
    /// CPU%); `mem_kb` is resident private memory; `disk_bytes`/`net_bytes` are
    /// cumulative file and socket I/O.
    pub cpu_ticks: u64,
    pub mem_kb: u64,
    pub disk_bytes: u64,
    pub net_bytes: u64,
}
static_assert_size!(ProcInfo, 96);

impl ProcInfo {
    pub const fn zeroed() -> Self {
        ProcInfo {
            pid: 0, ppid: 0, state: 0, priority: 0, uid: 0, exit_code: 0, name: [0; 32],
            cpu_ticks: 0, mem_kb: 0, disk_bytes: 0, net_bytes: 0,
        }
    }
    /// The NUL-terminated process name as a byte slice.
    pub fn name_bytes(&self) -> &[u8] {
        let len = self.name.iter().position(|&b| b == 0).unwrap_or(self.name.len());
        &self.name[..len]
    }
}

/// The current login session, filled by `session_info` (48 bytes on the wire).
#[repr(C)]
#[derive(Debug, Clone, Copy)]
pub struct SessionInfo {
    pub has_session: u32,
    pub uid: u32,
    pub gid: u32,
    pub privilege: u32, // 0=guest .. 3=root
    pub username: [u8; 32],
}
static_assert_size!(SessionInfo, 48);

impl SessionInfo {
    pub const fn zeroed() -> Self {
        SessionInfo { has_session: 0, uid: 0, gid: 0, privilege: 0, username: [0; 32] }
    }
}

/// One service-registry entry returned by `svc_list` (48 bytes on the wire).
/// `state`: 0=stopped 1=starting 2=running 3=stopping 4=failed 5=disabled.
#[repr(C)]
#[derive(Debug, Clone, Copy)]
pub struct SvcInfo {
    pub pid: u64,
    pub state: u32,
    pub autostart: u32,
    pub name: [u8; 32],
}
static_assert_size!(SvcInfo, 48);

impl SvcInfo {
    pub const fn zeroed() -> Self {
        SvcInfo { pid: 0, state: 0, autostart: 0, name: [0; 32] }
    }
    pub fn name_bytes(&self) -> &[u8] {
        let len = self.name.iter().position(|&b| b == 0).unwrap_or(self.name.len());
        &self.name[..len]
    }
}

/// `svc_ctl` actions.
pub const SVC_STOP: u64 = 0;
pub const SVC_START: u64 = 1;
pub const SVC_RESTART: u64 = 2;

/// Kernel/OS identification, filled by `uname` (192 bytes on the wire).
#[repr(C)]
#[derive(Debug, Clone, Copy)]
pub struct SysUname {
    pub sysname: [u8; 32],
    pub nodename: [u8; 32],
    pub release: [u8; 32],
    pub version: [u8; 64],
    pub machine: [u8; 32],
}
static_assert_size!(SysUname, 192);

impl SysUname {
    pub const fn zeroed() -> Self {
        SysUname { sysname: [0; 32], nodename: [0; 32], release: [0; 32], version: [0; 64], machine: [0; 32] }
    }
}

/// System resource snapshot, filled by `sysinfo` (40 bytes on the wire).
#[repr(C)]
#[derive(Debug, Clone, Copy)]
pub struct SysInfo {
    /// Uptime in timer ticks (100 Hz → seconds = ticks / 100).
    pub uptime_ticks: u64,
    pub heap_allocated: u64,
    pub heap_peak: u64,
    pub frames_allocated: u64,
    pub process_count: u32,
    /// Bytes per `frames_allocated` unit (page size).
    pub mem_unit: u32,
}
static_assert_size!(SysInfo, 40);

impl SysInfo {
    pub const fn zeroed() -> Self {
        SysInfo { uptime_ticks: 0, heap_allocated: 0, heap_peak: 0, frames_allocated: 0, process_count: 0, mem_unit: 0 }
    }
}
