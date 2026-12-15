//! serviced — Service Daemon / Manager — MikroOS
//!
//! Kernel-side service supervisor.
//!
//! Policy daemons run as Ring-3 ELF programs under `/System/Services`; this
//! module starts, orders, health-checks, restarts and stops them.
//!
//! # Units
//! Built-in defaults are registered by [`init`]. At boot [`load_units`] reads
//! `/etc/services/*.conf` (root-owned, not group/world-writable, else ignored);
//! a unit with the name of a built-in overrides its fields, a new name adds a
//! service. One `key = value` per line, `#` comments:
//!
//! ```text
//! name        = logd                      # default: the file stem
//! description = Kernel log writer
//! exec        = /System/Services/logd     # ELF path (required for new units)
//! autostart   = yes
//! restart     = on-failure                # never | on-failure | always
//! restart_limit = 5                       # restarts before giving up
//! after       = fsd                       # start after these are READY
//! requires    = fsd                       # like after, plus: fails/stops with them
//! ready       = notify                    # started (default) | notify
//! ready_timeout = 15                      # s to wait for svc_ready (notify)
//! watchdog    = 30                        # s between heartbeats (0 = off)
//! ```
//!
//! # Ordering and readiness
//! Autostart services are started in topological order of `after`/`requires`
//! (cycles are reported and broken). A service is only started once each of
//! its dependencies is *ready*: `ready = started` services are ready as soon as
//! their process exists; `ready = notify` services call `svc_ready()`
//! (`SYS_SVC_NOTIFY`, `SVC_NOTIFY_READY`) — or are declared ready after
//! `ready_timeout` with a warning so a silent service can't wedge the boot.
//! A failed `requires` dependency fails its dependants; an `after` dependency
//! that failed or is disabled is simply skipped.
//!
//! # Health checks
//! With `watchdog = N`, a running service must call `svc_heartbeat()`
//! (`SVC_NOTIFY_WATCHDOG`) at least every N s; a missed deadline kills it with
//! exit code -6 and its restart policy applies.
//!
//! # Restart policy
//! `never` / `on-failure` (non-zero exit) / `always`, at most `restart_limit`
//! times, with exponential back-off (0, 100 ms, 200 ms … capped at 5 s). The
//! counter resets once the service has run for 60 s, so occasional crashes
//! over a long uptime don't exhaust it. Services that `requires` a restarted
//! service are restarted after it is ready again; if it fails for good they
//! are stopped.
//!
//! All the time-based work runs in [`drive`], called from the syscall-return
//! path at most once per timer tick (never from an interrupt).

use alloc::collections::BTreeMap;
use alloc::string::String;
use alloc::vec::Vec;
use alloc::format;
use core::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use spin::Mutex;
use lazy_static::lazy_static;

use crate::kernel::scheduler::ProcessId;

// ── Service state ─────────────────────────────────────────────────────────────

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ServiceState {
    Stopped,
    /// Process spawned; not yet ready (or waiting for dependencies).
    Starting,
    /// Ready: dependants may start.
    Running,
    Stopping,
    Failed,
    Disabled,
}

impl ServiceState {
    pub fn as_str(self) -> &'static str {
        match self {
            ServiceState::Stopped   => "stopped",
            ServiceState::Starting  => "starting",
            ServiceState::Running   => "running",
            ServiceState::Stopping  => "stopping",
            ServiceState::Failed    => "failed",
            ServiceState::Disabled  => "disabled",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RestartPolicy {
    Never,
    OnFailure,
    Always,
}

impl RestartPolicy {
    pub fn as_str(self) -> &'static str {
        match self {
            RestartPolicy::Never => "never",
            RestartPolicy::OnFailure => "on-failure",
            RestartPolicy::Always => "always",
        }
    }
    fn parse(s: &str) -> Option<Self> {
        match s {
            "never" | "no" => Some(RestartPolicy::Never),
            "on-failure" | "on_failure" | "onfailure" => Some(RestartPolicy::OnFailure),
            "always" => Some(RestartPolicy::Always),
            _ => None,
        }
    }
}

/// When a service counts as ready for its dependants.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ReadyMode {
    /// As soon as its process has been created.
    Started,
    /// When it calls `svc_ready()` (or after `ready_timeout`).
    Notify,
}

// ── Service kind ──────────────────────────────────────────────────────────────

/// How the service is invoked when started.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ServiceKind {
    /// A Rust `fn()` registered in the kernel.
    Builtin,
    /// An ELF binary at a VFS path (started with `elf::create_process`).
    Executable,
}

// ── Service record ────────────────────────────────────────────────────────────

const TICKS_PER_SEC: u64 = crate::kernel::interrupts::TIMER_FREQ_HZ;
/// Default time a `ready = notify` service gets to call `svc_ready()`.
const DEFAULT_READY_TIMEOUT_S: u64 = 15;
/// Uptime after which the restart counter is reset.
const STABLE_RESET_S: u64 = 60;
/// Back-off cap between restarts.
const MAX_BACKOFF_MS: u64 = 5000;

pub struct ServiceRecord {
    pub name:        String,
    pub description: String,
    pub kind:        ServiceKind,
    /// For `Executable` services: path to the ELF binary.
    pub exec_path:   Option<String>,
    /// For `Builtin` services: optional function pointer.
    pub run_fn:      Option<fn()>,
    pub state:       ServiceState,
    /// PID of the running process (if any).
    pub pid:         Option<ProcessId>,
    /// Whether the service starts automatically at boot.
    pub autostart:   bool,
    /// Restart-on-failure counter.
    pub restart_count: u32,
    pub restart_policy: RestartPolicy,
    pub restart_limit:  u32,
    pub last_exit_code: Option<i32>,
    pub log:            Vec<String>,
    /// Start only after these services are ready.
    pub after:          Vec<String>,
    /// Like `after`, and this service fails/stops together with them.
    pub requires:       Vec<String>,
    pub ready_mode:     ReadyMode,
    pub ready_timeout_ticks: u64,
    /// Heartbeat interval required while running (0 = no watchdog).
    pub watchdog_ticks: u64,
    /// Tick the current process was started / last heartbeat seen.
    pub started_tick:   u64,
    pub last_heartbeat: u64,
    /// Queued for start once its dependencies are ready.
    pub pending_start:  bool,
    /// Earliest tick a queued restart may run (back-off).
    pub restart_at:     Option<u64>,
    /// Defined or overridden by /etc/services/<file>.
    pub unit_file:      Option<String>,
}

impl ServiceRecord {
    fn base(name: &str, desc: &str, kind: ServiceKind) -> Self {
        ServiceRecord {
            name:          String::from(name),
            description:   String::from(desc),
            kind,
            exec_path:     None,
            run_fn:        None,
            state:         ServiceState::Stopped,
            pid:           None,
            autostart:     false,
            restart_count: 0,
            restart_policy: RestartPolicy::Never,
            restart_limit:  0,
            last_exit_code: None,
            log:            Vec::new(),
            after:          Vec::new(),
            requires:       Vec::new(),
            ready_mode:     ReadyMode::Started,
            ready_timeout_ticks: DEFAULT_READY_TIMEOUT_S * TICKS_PER_SEC,
            watchdog_ticks: 0,
            started_tick:   0,
            last_heartbeat: 0,
            pending_start:  false,
            restart_at:     None,
            unit_file:      None,
        }
    }

    fn new_builtin(name: &str, desc: &str, run_fn: fn(), autostart: bool) -> Self {
        let mut r = Self::base(name, desc, ServiceKind::Builtin);
        r.run_fn = Some(run_fn);
        r.autostart = autostart;
        r
    }

    fn new_executable(name: &str, desc: &str, path: &str, autostart: bool) -> Self {
        let mut r = Self::base(name, desc, ServiceKind::Executable);
        r.exec_path = Some(String::from(path));
        r.autostart = autostart;
        r.restart_policy = RestartPolicy::OnFailure;
        // Isolation layer: a Ring-3 service that crashes/OOMs/faults is an
        // isolated process (own address space) — the supervisor restarts it so
        // a single failure doesn't take the system down.
        r.restart_limit = 8;
        r
    }

    fn deps(&self) -> impl Iterator<Item = &String> {
        self.after.iter().chain(self.requires.iter())
    }

    fn is_live(&self) -> bool {
        matches!(self.state, ServiceState::Starting | ServiceState::Running) && self.pid.is_some()
    }
}

// ── Service daemon registry ───────────────────────────────────────────────────

pub struct ServiceDaemon {
    services: BTreeMap<String, ServiceRecord>,
    pending_restarts: Vec<String>,
    /// Dependants to bounce (stop + start once their dependency is ready
    /// again) or to stop for good — handled by `drive` outside exit paths.
    bounce: Vec<String>,
    stop_for_good: Vec<String>,
}

/// What a dependency means for a dependant waiting to start.
enum DepStatus {
    Ready,
    Wait,
    Failed,
}

impl ServiceDaemon {
    pub fn new() -> Self {
        ServiceDaemon {
            services: BTreeMap::new(),
            pending_restarts: Vec::new(),
            bounce: Vec::new(),
            stop_for_good: Vec::new(),
        }
    }

    // ── Registration ─────────────────────────────────────────────────────────

    /// Register a built-in kernel service (backed by a Rust `fn()`).
    pub fn register_builtin(&mut self, name: &str, desc: &str, run_fn: fn(), autostart: bool) {
        self.services.insert(
            String::from(name),
            ServiceRecord::new_builtin(name, desc, run_fn, autostart),
        );
    }

    /// Register an ELF-backed service.
    pub fn register_executable(&mut self, name: &str, desc: &str, path: &str, autostart: bool) {
        self.services.insert(
            String::from(name),
            ServiceRecord::new_executable(name, desc, path, autostart),
        );
    }

    pub fn set_restart_policy(
        &mut self,
        name: &str,
        policy: RestartPolicy,
        limit: u32,
    ) -> Result<(), String> {
        let svc = self.services.get_mut(name)
            .ok_or_else(|| format!("service '{}' not found", name))?;
        svc.restart_policy = policy;
        svc.restart_limit = limit;
        Ok(())
    }

    /// Set ordering/readiness metadata of a registered service.
    pub fn set_deps(&mut self, name: &str, after: &[&str], requires: &[&str], ready: ReadyMode) {
        if let Some(svc) = self.services.get_mut(name) {
            svc.after = after.iter().map(|s| String::from(*s)).collect();
            svc.requires = requires.iter().map(|s| String::from(*s)).collect();
            svc.ready_mode = ready;
        }
    }

    pub fn set_watchdog_secs(&mut self, name: &str, secs: u64) {
        if let Some(svc) = self.services.get_mut(name) {
            svc.watchdog_ticks = secs * TICKS_PER_SEC;
        }
    }

    // ── Lifecycle ─────────────────────────────────────────────────────────────

    /// Start a service by name (its `requires` dependencies first, if they are
    /// stopped). Returns Ok(pid) or Err(reason). Does not wait for readiness.
    pub fn start(&mut self, name: &str) -> Result<ProcessId, String> {
        self.start_depth(name, 0)
    }

    fn start_depth(&mut self, name: &str, depth: u32) -> Result<ProcessId, String> {
        if depth > 8 {
            return Err(format!("service '{}': dependency chain too deep (cycle?)", name));
        }
        let requires = {
            let svc = self.services.get(name)
                .ok_or_else(|| format!("service '{}' not found", name))?;
            if svc.is_live() {
                return Err(format!("service '{}' is already running", name));
            }
            if svc.state == ServiceState::Disabled {
                return Err(format!("service '{}' is disabled", name));
            }
            svc.requires.clone()
        };
        for dep in requires.iter() {
            let live = self.services.get(dep).map(|d| d.is_live());
            match live {
                None => return Err(format!("service '{}' requires unknown service '{}'", name, dep)),
                Some(true) => {}
                Some(false) => {
                    if let Err(e) = self.start_depth(dep, depth + 1) {
                        if let Some(svc) = self.services.get_mut(name) {
                            svc.state = ServiceState::Failed;
                            push_service_log(svc, format!("dependency '{}' failed: {}", dep, e));
                        }
                        return Err(format!("service '{}': dependency '{}' failed: {}", name, dep, e));
                    }
                }
            }
        }
        self.spawn_service(name)
    }

    /// Create the service's process (no dependency handling).
    fn spawn_service(&mut self, name: &str) -> Result<ProcessId, String> {
        let now = crate::kernel::interrupts::get_ticks();
        let svc = self.services.get_mut(name)
            .ok_or_else(|| format!("service '{}' not found", name))?;
        svc.pending_start = false;
        svc.restart_at = None;
        svc.state = ServiceState::Starting;
        push_service_log(svc, String::from("starting"));

        match svc.kind {
            ServiceKind::Builtin => {
                // Allocate a real scheduler process entry so the service has a proper PID.
                let pid = crate::kernel::scheduler::spawn(
                    &alloc::format!("svc:{}", name),
                    crate::kernel::scheduler::Priority::Normal,
                );
                svc.pid   = Some(pid);
                svc.state = ServiceState::Running;
                svc.last_exit_code = None;
                svc.started_tick = now;
                svc.last_heartbeat = now;
                push_service_log(svc, format!("running pid={}", pid));
                crate::serial_println!("[serviced] started builtin '{}' pid={}", name, pid);
                // Run the service body inline (cooperative kernel).
                if let Some(f) = svc.run_fn {
                    f();
                }
                Ok(pid)
            }
            ServiceKind::Executable => {
                let path = svc.exec_path.clone().unwrap_or_default();
                // Read ELF from VFS and spawn.
                let data = {
                    let fs = crate::servers::filesystem::FILESYSTEM.lock();
                    match fs.read_file(&path) {
                        Ok(d) => d.to_vec(),
                        Err(e) => {
                            svc.state = ServiceState::Failed;
                            push_service_log(svc, format!("cannot read '{}'", path));
                            return Err(format!("cannot read '{}': {:?}", path, e));
                        }
                    }
                };

                let env = default_env_strings();
                match crate::kernel::elf::create_process_env(&path, &data, Vec::new(), &env) {
                    Ok(pid) => {
                        svc.pid   = Some(pid);
                        svc.last_exit_code = None;
                        svc.started_tick = now;
                        svc.last_heartbeat = now;
                        svc.state = if svc.ready_mode == ReadyMode::Started {
                            ServiceState::Running
                        } else {
                            ServiceState::Starting
                        };
                        crate::kernel::syscall::set_process_cwd(pid, "/");
                        crate::kernel::syscall::env_set_default(pid);
                        let mut ctx = if name == "gfxd" {
                            crate::kernel::security::SecurityContext::driver(pid, name)
                        } else {
                            crate::kernel::security::SecurityContext::service(pid, name)
                        };
                        // Layer on this binary's per-path capability grant (e.g. the
                        // compositor's DISPLAY_SERVER+INPUT_SERVER). These are
                        // NON_INHERITABLE, so the apps it spawns can't get them.
                        ctx.capabilities = ctx
                            .capabilities
                            .grant(crate::kernel::security::extra_caps_for_path(&path))
                            .grant(service_extra_caps(name));
                        crate::kernel::security::SECURITY.write().register_process(ctx);
                        push_service_log(svc, format!("running pid={}", pid));
                        crate::serial_println!(
                            "[serviced] started '{}' pid={}{}",
                            name, pid,
                            if svc.ready_mode == ReadyMode::Notify { " (waiting for svc_ready)" } else { "" }
                        );
                        if svc.ready_mode == ReadyMode::Started {
                            KICK.store(true, Ordering::Release);
                        }
                        Ok(pid)
                    }
                    Err(e) => {
                        svc.state = ServiceState::Failed;
                        push_service_log(svc, format!("start failed: {}", e.as_str()));
                        crate::serial_println!("[serviced] '{}' start failed: {}", name, e.as_str());
                        Err(format!("ELF load failed: {}", e.as_str()))
                    }
                }
            }
        }
    }

    /// Stop a service (its live `requires`-dependants first).
    pub fn stop(&mut self, name: &str) -> Result<(), String> {
        self.stop_depth(name, 0)
    }

    fn stop_depth(&mut self, name: &str, depth: u32) -> Result<(), String> {
        {
            let svc = self.services.get(name)
                .ok_or_else(|| format!("service '{}' not found", name))?;
            if !svc.is_live() {
                return Err(format!("service '{}' is not running", name));
            }
        }
        if depth < 8 {
            for dep in self.dependants_of(name, true) {
                if self.services.get(&dep).map_or(false, |d| d.is_live()) {
                    crate::serial_println!("[serviced] stopping '{}' (requires '{}')", dep, name);
                    let _ = self.stop_depth(&dep, depth + 1);
                }
            }
        }
        let svc = self.services.get_mut(name).unwrap();
        svc.state = ServiceState::Stopping;
        svc.pending_start = false;
        svc.restart_at = None;
        if let Some(pid) = svc.pid.filter(|&p| p != 0) {
            crate::kernel::scheduler::terminate_service_process(pid, 0);
        }
        svc.state = ServiceState::Stopped;
        svc.pid   = None;
        svc.last_exit_code = Some(0);
        push_service_log(svc, String::from("stopped"));
        crate::serial_println!("[serviced] stopped '{}'", name);
        Ok(())
    }

    /// Restart a service (stop then start).
    pub fn restart(&mut self, name: &str) -> Result<ProcessId, String> {
        // Stop silently if running.
        let _ = self.stop(name);
        self.start(name)
    }

    /// Enable/disable autostart.
    pub fn enable(&mut self, name: &str) -> Result<(), String> {
        let svc = self.services.get_mut(name)
            .ok_or_else(|| format!("service '{}' not found", name))?;
        svc.autostart = true;
        if svc.state == ServiceState::Disabled { svc.state = ServiceState::Stopped; }
        Ok(())
    }

    pub fn disable(&mut self, name: &str) -> Result<(), String> {
        let svc = self.services.get_mut(name)
            .ok_or_else(|| format!("service '{}' not found", name))?;
        svc.autostart = false;
        svc.pending_start = false;
        if !svc.is_live() {
            svc.state = ServiceState::Disabled;
        }
        Ok(())
    }

    // ── Queries ───────────────────────────────────────────────────────────────

    pub fn get(&self, name: &str) -> Option<&ServiceRecord> {
        self.services.get(name)
    }

    pub fn list(&self) -> Vec<&ServiceRecord> {
        self.services.values().collect()
    }

    /// Services that list `name` in `requires` (and, unless `requires_only`,
    /// in `after`).
    fn dependants_of(&self, name: &str, requires_only: bool) -> Vec<String> {
        self.services
            .values()
            .filter(|s| {
                s.requires.iter().any(|d| d == name)
                    || (!requires_only && s.after.iter().any(|d| d == name))
            })
            .map(|s| s.name.clone())
            .collect()
    }

    /// Topological order (dependencies first) of `names` over after+requires.
    /// Cycles are logged and broken in name order.
    pub fn topo_order(&self, names: &[String]) -> Vec<String> {
        let set: Vec<&String> = names.iter().collect();
        let mut indeg: BTreeMap<&str, usize> = BTreeMap::new();
        for n in &set {
            let deps = self.services.get(n.as_str()).map(|s| {
                s.deps().filter(|d| set.iter().any(|x| x == d)).count()
            }).unwrap_or(0);
            indeg.insert(n.as_str(), deps);
        }
        let mut order: Vec<String> = Vec::new();
        loop {
            let ready: Vec<&str> = indeg.iter().filter(|(_, &d)| d == 0).map(|(n, _)| *n).collect();
            let pick: Vec<&str> = if ready.is_empty() {
                match indeg.keys().next() {
                    Some(n) => {
                        crate::serial_println!("[serviced] WARNING: dependency cycle involving '{}'; breaking it", n);
                        alloc::vec![*n]
                    }
                    None => break,
                }
            } else {
                ready
            };
            for n in pick {
                indeg.remove(n);
                order.push(String::from(n));
                for (m, d) in indeg.iter_mut() {
                    if let Some(s) = self.services.get(*m) {
                        let c = s.deps().filter(|x| x.as_str() == n).count();
                        *d = d.saturating_sub(c);
                    }
                }
            }
        }
        order
    }

    /// Reverse dependency order of every live service: dependants first.
    /// Used by the shutdown path.
    pub fn shutdown_order(&self) -> Vec<(String, ProcessId)> {
        let live: Vec<String> = self.services.values().filter(|s| s.is_live()).map(|s| s.name.clone()).collect();
        let mut order = self.topo_order(&live);
        order.reverse();
        order
            .into_iter()
            .filter_map(|n| self.services.get(&n).and_then(|s| s.pid.map(|p| (n.clone(), p))))
            .collect()
    }

    /// Is `pid` a supervised service process?
    pub fn is_service_pid(&self, pid: ProcessId) -> bool {
        self.services.values().any(|s| s.pid == Some(pid))
    }

    /// Mark every service as being stopped for shutdown (no restarts).
    pub fn begin_shutdown(&mut self) {
        for s in self.services.values_mut() {
            s.pending_start = false;
            s.restart_at = None;
            if s.is_live() {
                s.state = ServiceState::Stopping;
            }
        }
        self.pending_restarts.clear();
        self.bounce.clear();
        self.stop_for_good.clear();
    }

    fn dep_status(&self, dep: &str, required: bool) -> DepStatus {
        match self.services.get(dep) {
            None => if required { DepStatus::Failed } else { DepStatus::Ready },
            Some(d) => match d.state {
                ServiceState::Running => DepStatus::Ready,
                ServiceState::Starting => DepStatus::Wait,
                ServiceState::Failed => {
                    if d.restart_at.is_some() || d.pending_start {
                        DepStatus::Wait
                    } else if required {
                        DepStatus::Failed
                    } else {
                        DepStatus::Ready
                    }
                }
                ServiceState::Stopped | ServiceState::Stopping => {
                    if d.pending_start || d.restart_at.is_some() {
                        DepStatus::Wait
                    } else if required {
                        DepStatus::Failed
                    } else {
                        DepStatus::Ready
                    }
                }
                ServiceState::Disabled => if required { DepStatus::Failed } else { DepStatus::Ready },
            },
        }
    }

    /// Start every pending service whose dependencies are ready, in
    /// topological order. Returns how many were started.
    fn kick(&mut self) -> usize {
        let pending: Vec<String> = self.services.values().filter(|s| s.pending_start).map(|s| s.name.clone()).collect();
        if pending.is_empty() {
            return 0;
        }
        let mut started = 0;
        for name in self.topo_order(&pending) {
            let (after, requires) = match self.services.get(&name) {
                Some(s) if s.pending_start => (s.after.clone(), s.requires.clone()),
                _ => continue,
            };
            let mut blocked = false;
            let mut failed: Option<String> = None;
            for d in after.iter() {
                match self.dep_status(d, false) {
                    DepStatus::Ready => {}
                    _ => blocked = true,
                }
            }
            let mut pull: Vec<String> = Vec::new();
            for d in requires.iter() {
                match self.dep_status(d, true) {
                    DepStatus::Ready => {}
                    DepStatus::Wait => blocked = true,
                    DepStatus::Failed => {
                        // A stopped (not failed/disabled) requirement is pulled in.
                        let pullable = self.services.get(d).map_or(false, |x| {
                            matches!(x.state, ServiceState::Stopped) && x.pid.is_none()
                        });
                        if pullable {
                            pull.push(d.clone());
                            blocked = true;
                        } else {
                            failed = Some(d.clone());
                        }
                    }
                }
            }
            for d in pull {
                crate::serial_println!("[serviced] '{}' pulls in required service '{}'", name, d);
                let _ = self.spawn_service(&d);
            }
            if let Some(d) = failed {
                if let Some(s) = self.services.get_mut(&name) {
                    s.pending_start = false;
                    s.state = ServiceState::Failed;
                    push_service_log(s, format!("not started: required '{}' failed", d));
                }
                crate::serial_println!("[serviced] '{}' not started: required service '{}' failed", name, d);
                continue;
            }
            if blocked {
                continue;
            }
            if self.spawn_service(&name).is_ok() {
                started += 1;
            }
        }
        started
    }

    /// Queue all services marked `autostart` and start those whose
    /// dependencies are satisfied; the rest start from [`drive`] as their
    /// dependencies become ready.
    pub fn start_autostart_services(&mut self) {
        let names: Vec<String> = self.services.values()
            .filter(|s| s.autostart && s.state != ServiceState::Disabled && !s.is_live())
            .map(|s| s.name.clone())
            .collect();
        let order = self.topo_order(&names);
        crate::serial_println!("[serviced] autostart order: {}", order.join(" -> "));
        for name in order.iter() {
            if let Some(s) = self.services.get_mut(name) {
                s.pending_start = true;
            }
        }
        self.kick();
    }

    pub fn process_pending_restarts(&mut self) {
        let now = crate::kernel::interrupts::get_ticks();
        let names = core::mem::take(&mut self.pending_restarts);
        for name in names {
            let due = self.services.get(&name).and_then(|s| s.restart_at).map_or(true, |t| t <= now);
            if !due {
                self.pending_restarts.push(name);
                continue;
            }
            // Dependencies first: a restart waits for its `requires` like a start.
            if let Some(s) = self.services.get_mut(&name) {
                s.restart_at = None;
                s.pending_start = true;
            }
        }
        self.kick();
    }

    /// `svc_notify` from a service process. Returns false if `pid` is not one.
    pub fn notify(&mut self, pid: ProcessId, kind: u64) -> bool {
        let now = crate::kernel::interrupts::get_ticks();
        let Some(svc) = self.services.values_mut().find(|s| s.pid == Some(pid)) else {
            return false;
        };
        match kind {
            mikro_abi::SVC_NOTIFY_READY => {
                svc.last_heartbeat = now;
                if svc.state == ServiceState::Starting {
                    svc.state = ServiceState::Running;
                    push_service_log(svc, String::from("ready"));
                    crate::serial_println!(
                        "[serviced] '{}' ready after {} ms",
                        svc.name,
                        (now.saturating_sub(svc.started_tick)) * 1000 / TICKS_PER_SEC
                    );
                    KICK.store(true, Ordering::Release);
                }
            }
            mikro_abi::SVC_NOTIFY_WATCHDOG => svc.last_heartbeat = now,
            mikro_abi::SVC_NOTIFY_STOPPING => push_service_log(svc, String::from("stopping (notified)")),
            _ => return false,
        }
        true
    }

    /// Called from scheduler/timer when a process dies — update service state.
    pub fn on_process_exit(&mut self, pid: ProcessId, exit_code: i32) {
        let now = crate::kernel::interrupts::get_ticks();
        let mut restart_names = Vec::new();
        let mut failed_for_good = Vec::new();
        for svc in self.services.values_mut() {
            if svc.pid == Some(pid) {
                svc.pid = None;
                svc.last_exit_code = Some(exit_code);
                if svc.state == ServiceState::Stopping {
                    // Shutdown or an explicit stop: never restart.
                    svc.state = ServiceState::Stopped;
                    push_service_log(svc, format!("exited {} while stopping", exit_code));
                    continue;
                }
                let should_restart = match svc.restart_policy {
                    RestartPolicy::Never => false,
                    RestartPolicy::OnFailure => exit_code != 0,
                    RestartPolicy::Always => true,
                } && svc.restart_count < svc.restart_limit;

                if should_restart {
                    svc.state = ServiceState::Failed;
                    let delay_ms = if svc.restart_count == 0 {
                        0
                    } else {
                        (100u64 << (svc.restart_count - 1).min(10)).min(MAX_BACKOFF_MS)
                    };
                    svc.restart_count += 1;
                    svc.restart_at = Some(now + crate::kernel::interrupts::ms_to_ticks(delay_ms));
                    push_service_log(
                        svc,
                        format!("exit {}: restart in {} ms ({}/{})", exit_code, delay_ms, svc.restart_count, svc.restart_limit),
                    );
                    restart_names.push(svc.name.clone());
                    // Flag the auto-driver (syscall-return path) to actually re-spawn
                    // it — otherwise the restart sits in the queue forever and a
                    // crashed compositor never comes back (the permanent freeze).
                    RESTART_PENDING.store(true, Ordering::Release);
                    crate::serial_println!(
                        "[serviced] service '{}' exited {}, restart in {} ms ({}/{})",
                        svc.name, exit_code, delay_ms, svc.restart_count, svc.restart_limit
                    );
                } else if exit_code != 0 {
                    svc.state = ServiceState::Failed;
                    push_service_log(svc, format!("failed exit {}", exit_code));
                    failed_for_good.push(svc.name.clone());
                    // A service crashing with no restart left is the prime suspect
                    // for a frozen desktop: if it's the compositor/window server,
                    // nothing repaints or routes input again. Make that explicit.
                    let exhausted = svc.restart_count >= svc.restart_limit
                        && svc.restart_policy != RestartPolicy::Never;
                    crate::serial_println!(
                        "[serviced] service '{}' failed (exit {}){}",
                        svc.name,
                        exit_code,
                        if exhausted { " — RESTART LIMIT EXHAUSTED, service permanently DOWN (UI will freeze if this is the compositor)" } else { "" }
                    );
                } else {
                    svc.state = ServiceState::Stopped;
                    push_service_log(svc, String::from("exited cleanly"));
                    failed_for_good.push(svc.name.clone());
                }
            }
        }
        // Dependants (requires=) follow their dependency: bounced when it is
        // being restarted, stopped when it is gone for good. Done later by
        // `drive` — this runs on the exit path, where killing is not allowed.
        for name in restart_names.iter() {
            for d in self.dependants_of(name, true) {
                if !self.bounce.contains(&d) {
                    self.bounce.push(d);
                }
            }
        }
        for name in failed_for_good.iter() {
            for d in self.dependants_of(name, true) {
                if !self.stop_for_good.contains(&d) {
                    self.stop_for_good.push(d);
                }
            }
        }
        if !self.bounce.is_empty() || !self.stop_for_good.is_empty() {
            KICK.store(true, Ordering::Release);
        }
        self.pending_restarts.extend(restart_names);
    }

    /// Periodic work (see module docs). Returns pids whose watchdog expired
    /// and dependants to terminate: the caller kills them with no daemon lock
    /// held (termination re-enters `on_process_exit`).
    fn housekeeping(&mut self, now: u64) -> Vec<(ProcessId, i32)> {
        let mut kill = Vec::new();
        for svc in self.services.values_mut() {
            // Readiness timeout.
            if svc.state == ServiceState::Starting
                && svc.ready_mode == ReadyMode::Notify
                && svc.pid.is_some()
                && now.saturating_sub(svc.started_tick) > svc.ready_timeout_ticks
            {
                svc.state = ServiceState::Running;
                push_service_log(svc, String::from("ready timeout: assuming ready"));
                crate::serial_println!(
                    "[serviced] WARNING: '{}' did not call svc_ready within {} s; treating it as ready",
                    svc.name, svc.ready_timeout_ticks / TICKS_PER_SEC
                );
                KICK.store(true, Ordering::Release);
            }
            // Liveness watchdog.
            if svc.state == ServiceState::Running && svc.watchdog_ticks > 0 {
                if let Some(pid) = svc.pid {
                    if now.saturating_sub(svc.last_heartbeat) > svc.watchdog_ticks {
                        push_service_log(svc, String::from("watchdog timeout: killing"));
                        crate::serial_println!(
                            "[serviced] '{}' (pid={}) missed its {} s watchdog; killing it",
                            svc.name, pid, svc.watchdog_ticks / TICKS_PER_SEC
                        );
                        svc.last_heartbeat = now; // don't re-fire before the kill lands
                        kill.push((pid, -6));
                    }
                }
            }
            // Stable for a while: forgive old crashes.
            if svc.state == ServiceState::Running
                && svc.restart_count > 0
                && now.saturating_sub(svc.started_tick) > STABLE_RESET_S * TICKS_PER_SEC
            {
                svc.restart_count = 0;
                push_service_log(svc, String::from("stable: restart counter reset"));
            }
        }
        // Dependants of a restarting service: kill now (they are re-queued
        // to start once it is ready), or stop for good.
        for name in core::mem::take(&mut self.bounce) {
            if let Some(s) = self.services.get_mut(&name) {
                // Only a dependant that is actually running is bounced; one that
                // already exited (or never started) stays as it is.
                if let Some(pid) = s.pid.take() {
                    crate::serial_println!("[serviced] restarting '{}' with its required dependency", name);
                    push_service_log(s, String::from("dependency restarted: bouncing"));
                    s.state = ServiceState::Stopped;
                    s.pending_start = true;
                    kill.push((pid, 0));
                }
            }
        }
        for name in core::mem::take(&mut self.stop_for_good) {
            if let Some(s) = self.services.get_mut(&name) {
                s.pending_start = false;
                if let Some(pid) = s.pid.take() {
                    crate::serial_println!("[serviced] stopping '{}': required dependency is down", name);
                    push_service_log(s, String::from("required dependency down: stopped"));
                    s.state = ServiceState::Stopped;
                    kill.push((pid, 0));
                }
            }
        }
        kill
    }
}

fn push_service_log(svc: &mut ServiceRecord, entry: String) {
    if svc.log.len() >= 16 {
        let _ = svc.log.remove(0);
    }
    svc.log.push(entry);
}

/// Per-service capability grants on top of SERVICE_DEFAULT + the per-path
/// grant. logd reads the kernel log ring (SYS_AUDIT) and unlinks the oldest
/// rotated file (FS_DELETE).
fn service_extra_caps(name: &str) -> u64 {
    use crate::kernel::security::Capability;
    match name {
        "logd" => Capability::SYS_AUDIT | Capability::FS_DELETE,
        _ => 0,
    }
}

fn default_env_strings() -> Vec<String> {
    ["PATH=/System/bin", "HOME=/", "LANG=C.UTF-8", "TERM=vt100"]
        .iter()
        .map(|s| String::from(*s))
        .collect()
}

// ── Background job table (for `exec &` shell background jobs) ────────────────

/// A background job spawned by the shell.
#[derive(Debug, Clone)]
pub struct BackgroundJob {
    pub job_id:   usize,
    pub pid:      ProcessId,
    pub name:     String,
    pub state:    ServiceState,
}

pub struct JobTable {
    jobs:      Vec<BackgroundJob>,
    next_id:   usize,
}

impl JobTable {
    pub fn new() -> Self {
        JobTable { jobs: Vec::new(), next_id: 1 }
    }

    pub fn add(&mut self, pid: ProcessId, name: &str) -> usize {
        let id = self.next_id;
        self.next_id += 1;
        self.jobs.push(BackgroundJob {
            job_id: id,
            pid,
            name:  String::from(name),
            state: ServiceState::Running,
        });
        id
    }

    pub fn list(&self) -> &[BackgroundJob] {
        &self.jobs
    }

    pub fn remove_pid(&mut self, pid: ProcessId) {
        self.jobs.retain(|j| j.pid != pid);
    }

    pub fn on_process_exit(&mut self, pid: ProcessId) {
        for j in self.jobs.iter_mut() {
            if j.pid == pid {
                j.state = ServiceState::Stopped;
            }
        }
    }

    /// Drain and return all Done (Stopped) jobs — used by `jobs` to print then
    /// clear them, matching bash's "Done" notification behaviour.
    pub fn take_done(&mut self) -> Vec<BackgroundJob> {
        let mut done = Vec::new();
        self.jobs.retain(|j| {
            if j.state == ServiceState::Stopped {
                done.push(j.clone());
                false
            } else {
                true
            }
        });
        done
    }

    /// Mark a job as killed and remove it entirely.
    pub fn kill_pid(&mut self, pid: ProcessId) {
        self.jobs.retain(|j| j.pid != pid);
    }
}

// ── Globals ───────────────────────────────────────────────────────────────────

lazy_static! {
    pub static ref SERVICE_DAEMON: Mutex<ServiceDaemon> = Mutex::new(ServiceDaemon::new());
    pub static ref JOB_TABLE:      Mutex<JobTable>      = Mutex::new(JobTable::new());
}

/// Set when a crashed service's restart is queued, cleared once driven. A fast
/// gate so [`drive_pending_restarts`] is a single atomic load on the common path.
static RESTART_PENDING: AtomicBool = AtomicBool::new(false);
/// Something changed that may let a queued service start (readiness, exit).
static KICK: AtomicBool = AtomicBool::new(false);
/// Last tick [`drive`] ran its periodic pass.
static LAST_DRIVE: AtomicU64 = AtomicU64::new(0);
/// Set by the shutdown path: no more starts or restarts.
static SHUTTING_DOWN: AtomicBool = AtomicBool::new(false);

/// Re-spawn any queued service restarts. MUST be called from a regularly-reached,
/// lock-free, non-interrupt context (the syscall-return path) — NOT from the
/// crashing process's exit path (which runs under teardown locks) and NOT from the
/// timer ISR (restart does ELF load + process creation, far too heavy for an
/// interrupt). This is what makes a crashed COMPOSITOR actually come back: its
/// restart is queued during teardown, then driven here on the next syscall any
/// surviving process makes (services `sleep` every tick, so within ~1 tick). Cheap
/// (one atomic load) when nothing is pending.
pub fn drive_pending_restarts() {
    if !RESTART_PENDING.swap(false, Ordering::AcqRel) {
        return;
    }
    if SHUTTING_DOWN.load(Ordering::Acquire) {
        return;
    }
    // Drain the queue (a restart re-queued between the swap and here is caught on
    // the next call, since the queuer re-sets the flag). Back-off-delayed ones
    // stay queued and are retried by `drive`.
    SERVICE_DAEMON.lock().process_pending_restarts();
}

/// Service-manager housekeeping: delayed restarts, dependency-ordered starts,
/// readiness timeouts, watchdogs, dependant bounces. Called from the
/// syscall-return path; runs at most once per timer tick unless kicked.
pub fn drive() {
    if SHUTTING_DOWN.load(Ordering::Acquire) {
        return;
    }
    let now = crate::kernel::interrupts::get_ticks();
    let kicked = KICK.load(Ordering::Acquire);
    let last = LAST_DRIVE.load(Ordering::Relaxed);
    if !kicked && now == last {
        return;
    }
    if LAST_DRIVE.compare_exchange(last, now, Ordering::AcqRel, Ordering::Relaxed).is_err() && !kicked {
        return; // another CPU took this tick
    }
    let kill = x86_64::instructions::interrupts::without_interrupts(|| {
        let Some(mut sd) = SERVICE_DAEMON.try_lock() else {
            return Vec::new();
        };
        KICK.store(false, Ordering::Release);
        let kill = sd.housekeeping(now);
        if !sd.pending_restarts.is_empty() {
            sd.process_pending_restarts();
        }
        sd.kick();
        kill
    });
    for (pid, code) in kill {
        if code == 0 {
            crate::kernel::scheduler::terminate_service_process(pid, 0);
        } else {
            crate::kernel::scheduler::terminate_process_with_exit(pid, code);
        }
    }
}

/// `SYS_SVC_NOTIFY` entry point.
pub fn notify(pid: ProcessId, kind: u64) -> bool {
    x86_64::instructions::interrupts::without_interrupts(|| SERVICE_DAEMON.lock().notify(pid, kind))
}

/// Shutdown: stop restarting/starting services. Returns the live services in
/// reverse dependency order (dependants first).
pub fn begin_shutdown() -> Vec<(String, ProcessId)> {
    SHUTTING_DOWN.store(true, Ordering::Release);
    x86_64::instructions::interrupts::without_interrupts(|| {
        let mut sd = SERVICE_DAEMON.lock();
        let order = sd.shutdown_order();
        sd.begin_shutdown();
        order
    })
}

// ── Unit files ────────────────────────────────────────────────────────────────

/// Directory holding unit files.
pub const UNIT_DIR: &str = "/etc/services";

fn parse_bool(v: &str) -> Option<bool> {
    match v {
        "1" | "yes" | "on" | "true" => Some(true),
        "0" | "no" | "off" | "false" => Some(false),
        _ => None,
    }
}

fn parse_list(v: &str) -> Vec<String> {
    v.split(|c: char| c == ',' || c.is_whitespace())
        .map(|s| s.trim())
        .filter(|s| !s.is_empty())
        .map(String::from)
        .collect()
}

/// Apply one unit file's text. Returns the service name on success.
fn apply_unit(sd: &mut ServiceDaemon, file: &str, text: &str) -> Result<String, String> {
    let stem = file.rsplit('/').next().unwrap_or(file).trim_end_matches(".conf");
    let mut kv: Vec<(String, String)> = Vec::new();
    for raw in text.lines() {
        let line = raw.split('#').next().unwrap_or("").trim();
        if line.is_empty() {
            continue;
        }
        let (k, v) = line.split_once('=').ok_or_else(|| format!("bad line '{}'", line))?;
        kv.push((String::from(k.trim()), String::from(v.trim())));
    }
    let get = |key: &str| kv.iter().rev().find(|(k, _)| k == key).map(|(_, v)| v.as_str());
    let name = String::from(get("name").unwrap_or(stem));
    if name.is_empty() || name.len() > 31 || !name.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_') {
        return Err(format!("invalid service name '{}'", name));
    }
    if !sd.services.contains_key(&name) {
        let exec = get("exec").ok_or_else(|| String::from("new unit needs exec="))?;
        if !exec.starts_with('/') || exec.contains("..") {
            return Err(format!("exec must be an absolute path: '{}'", exec));
        }
        sd.register_executable(&name, get("description").unwrap_or("unit-file service"), exec, false);
    }
    let svc = sd.services.get_mut(&name).unwrap();
    for (k, v) in kv.iter() {
        let v = v.as_str();
        let ok = match k.as_str() {
            "name" => true,
            "description" => { svc.description = String::from(v); true }
            "exec" => {
                if v.starts_with('/') && !v.contains("..") {
                    svc.kind = ServiceKind::Executable;
                    svc.exec_path = Some(String::from(v));
                    true
                } else { false }
            }
            "autostart" | "enabled" => parse_bool(v).map(|b| svc.autostart = b).is_some(),
            "restart" => RestartPolicy::parse(v).map(|p| svc.restart_policy = p).is_some(),
            "restart_limit" => v.parse::<u32>().ok().filter(|n| *n <= 100).map(|n| svc.restart_limit = n).is_some(),
            "after" => { svc.after = parse_list(v); true }
            "requires" => { svc.requires = parse_list(v); true }
            "ready" => match v {
                "notify" => { svc.ready_mode = ReadyMode::Notify; true }
                "started" | "exec" | "simple" => { svc.ready_mode = ReadyMode::Started; true }
                _ => false,
            },
            "ready_timeout" => v.parse::<u64>().ok().filter(|n| (1..=600).contains(n))
                .map(|n| svc.ready_timeout_ticks = n * TICKS_PER_SEC).is_some(),
            "watchdog" => v.parse::<u64>().ok().filter(|n| *n <= 3600)
                .map(|n| svc.watchdog_ticks = n * TICKS_PER_SEC).is_some(),
            _ => false,
        };
        if !ok {
            crate::serial_println!("[serviced] {}: ignoring invalid '{} = {}'", file, k, v);
        }
    }
    svc.unit_file = Some(String::from(file));
    Ok(name)
}

/// Read `/etc/services/*.conf` (call after the persistent root is mounted and
/// before autostart). Untrusted files (not root-owned, or group/world
/// writable) are skipped: a unit runs a binary with service privileges.
pub fn load_units() {
    let files: Vec<(String, String)> = {
        let fs = crate::servers::filesystem::FILESYSTEM.lock();
        let entries = match fs.read_dir(UNIT_DIR) {
            Ok(e) => e,
            Err(_) => {
                crate::serial_println!("[serviced] no {} directory; using built-in service definitions", UNIT_DIR);
                return;
            }
        };
        let mut out = Vec::new();
        for e in entries {
            if !e.name.ends_with(".conf") {
                continue;
            }
            let path = format!("{}/{}", UNIT_DIR, e.name);
            if e.owner_uid != 0 || e.mode & 0o022 != 0 {
                crate::serial_println!(
                    "[serviced] SKIP {}: must be root-owned and not group/world-writable (uid={} mode={:o})",
                    path, e.owner_uid, e.mode
                );
                continue;
            }
            if let Ok(bytes) = fs.read_file(&path) {
                out.push((path, String::from_utf8_lossy(bytes).into_owned()));
            }
        }
        out
    };
    let mut sd = SERVICE_DAEMON.lock();
    for (path, text) in files {
        match apply_unit(&mut sd, &path, &text) {
            Ok(name) => crate::serial_println!("[serviced] unit {} -> service '{}'", path, name),
            Err(e) => crate::serial_println!("[serviced] unit {} rejected: {}", path, e),
        }
    }
}

// ── Init ──────────────────────────────────────────────────────────────────────

pub fn init() {
    let mut sd = SERVICE_DAEMON.lock();

    sd.register_executable(
        "serviced",
        "Ring-3 service supervisor daemon",
        "/System/Services/serviced",
        true,
    );
    let _ = sd.set_restart_policy("serviced", RestartPolicy::Always, 3);

    sd.register_executable(
        "gfxd",
        "Ring-3 graphics console driver",
        "/System/Services/gfxd",
        true,
    );
    let _ = sd.set_restart_policy("gfxd", RestartPolicy::Always, 3);

    // R2: Ring-3 filesystem server (Rust). Serves a real, mutable filesystem under
    // /fsd from user space (open/read/write/readdir/stat/unlink) and drives the disk
    // directly via the HW_BLOCK-gated SYS_BLK_*; the on-disk MikroFS port lands next.
    sd.register_executable(
        "fsd",
        "Ring-3 filesystem server (/fsd)",
        "/System/Services/fsd",
        true,
    );
    let _ = sd.set_restart_policy("fsd", RestartPolicy::OnFailure, 3);

    // R2 demo client: exercises the kernel→fsd FS path end-to-end. Autostarted ONLY
    // in verification builds (`--features fs_selftest`).
    sd.register_executable(
        "fstest",
        "R2 FS-RPC test client",
        "/System/Services/fstest",
        cfg!(feature = "fs_selftest"),
    );
    let _ = sd.set_restart_policy("fstest", RestartPolicy::OnFailure, 1);
    sd.set_deps("fstest", &["fsd"], &["fsd"], ReadyMode::Started);

    // R2 (network half): Ring-3 network daemon (raw NIC transport).
    sd.register_executable(
        "netd",
        "Ring-3 network daemon (raw NIC transport)",
        "/System/Services/netd",
        true,
    );
    let _ = sd.set_restart_policy("netd", RestartPolicy::OnFailure, 3);

    // GUI Phase 1: the Ring-3 compositor owns the linear framebuffer and draws
    // the desktop. Autostarted; restarted on failure.
    sd.register_executable(
        "compositor",
        "Ring-3 GUI compositor (owns the framebuffer)",
        "/System/compositor",
        true,
    );
    let _ = sd.set_restart_policy("compositor", RestartPolicy::OnFailure, 3);
    sd.set_deps("compositor", &["gfxd"], &[], ReadyMode::Started);

    // Log service: drains the kernel log ring into /var/log/kernel.log with
    // rotation. Signals readiness and sends watchdog heartbeats.
    sd.register_executable(
        "logd",
        "Ring-3 log service (/var/log/kernel.log)",
        "/System/Services/logd",
        true,
    );
    let _ = sd.set_restart_policy("logd", RestartPolicy::OnFailure, 5);
    sd.set_deps("logd", &["fsd"], &[], ReadyMode::Notify);
    sd.set_watchdog_secs("logd", 60);

    crate::serial_println!("[serviced] service daemon initialized ({} services)", sd.list().len());
}
