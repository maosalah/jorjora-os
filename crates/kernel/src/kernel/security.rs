//! MikroOS Security Module
//!
//! Implements capability-based security, privilege levels, and access control.
//! This is the core security infrastructure for the microkernel.

use alloc::collections::BTreeMap;
use alloc::vec::Vec;
use alloc::string::String;
use spin::RwLock;
use lazy_static::lazy_static;
use core::sync::atomic::{AtomicU64, Ordering};

use super::scheduler::ProcessId;

// ============================================================
// Privilege Levels (Ring Protection)
// ============================================================

/// CPU privilege rings - lower is more privileged
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
#[repr(u8)]
pub enum Ring {
    /// Kernel mode - full hardware access
    Kernel = 0,
    /// Device drivers - restricted hardware access
    Driver = 1,
    /// System services - no hardware access
    Service = 2,
    /// User applications - most restricted
    User = 3,
}

impl Ring {
    /// Check if this ring can access resources of another ring
    #[inline]
    pub fn can_access(self, target: Ring) -> bool {
        (self as u8) <= (target as u8)
    }
}

// ============================================================
// Capabilities - Fine-grained permission tokens
// ============================================================

/// Capability flags - each bit represents a specific permission
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Capability(u64);

impl Capability {
    // Memory capabilities
    pub const MEM_READ: u64       = 1 << 0;
    pub const MEM_WRITE: u64      = 1 << 1;
    pub const MEM_EXEC: u64       = 1 << 2;
    pub const MEM_ALLOC: u64      = 1 << 3;
    pub const MEM_MAP: u64        = 1 << 4;

    // GUI/server authority capabilities. Granted explicitly to specific system
    // services, NOT part of USER_DEFAULT and NOT inherited by spawned children
    // (see NON_INHERITABLE). DISPLAY_SERVER lets a process draw to / map the
    // framebuffer; INPUT_SERVER lets it drain raw keyboard/mouse input.
    pub const DISPLAY_SERVER: u64 = 1 << 5;
    pub const INPUT_SERVER: u64   = 1 << 6;
    /// Lets a process drive the kernel-shell bridge (`shell_exec`/`shell_interactive`/
    /// `shell_key`). Granted only to the GUI terminal binary.
    pub const SHELL_BRIDGE: u64   = 1 << 7;
    // Authentication agent: may call `sys_login` to establish the login session.
    // Granted only to the GUI greeter. NON_INHERITABLE so the desktop it gates
    // (and anything spawned later) cannot re-authenticate as another user.
    pub const LOGIN_AGENT: u64    = 1 << 15;

    // File system capabilities
    pub const FS_READ: u64        = 1 << 8;
    pub const FS_WRITE: u64       = 1 << 9;
    pub const FS_CREATE: u64      = 1 << 10;
    pub const FS_DELETE: u64      = 1 << 11;
    pub const FS_EXEC: u64        = 1 << 12;
    pub const FS_MOUNT: u64       = 1 << 13;
    pub const FS_CHOWN: u64       = 1 << 14;
    
    // Process capabilities
    pub const PROC_CREATE: u64    = 1 << 16;
    pub const PROC_KILL: u64      = 1 << 17;
    pub const PROC_SIGNAL: u64    = 1 << 18;
    pub const PROC_PTRACE: u64    = 1 << 19;
    /// Raise a thread/process above Normal scheduling priority (negative nice
    /// via `setpriority`). Root has it (ALL); Admin role gets it.
    pub const PROC_SCHED: u64     = 1 << 20;
    
    // IPC capabilities
    pub const IPC_SEND: u64       = 1 << 24;
    pub const IPC_RECV: u64       = 1 << 25;
    pub const IPC_CREATE_CHAN: u64 = 1 << 26;
    
    // Hardware capabilities
    pub const HW_IO_PORT: u64     = 1 << 32;
    pub const HW_INTERRUPT: u64   = 1 << 33;
    pub const HW_DMA: u64         = 1 << 34;
    // Full device enumeration: io_base / irq / owner_pid / driver internals via
    // `IOCTL_DRIVER_INFO`. Without it a caller still sees device id/class/state/name
    // (a useful inventory) but the hardware-attack-relevant fields are redacted.
    pub const HW_ENUM: u64        = 1 << 35;
    /// Raw block-device (disk sector) access via SYS_BLK_*. Bypasses filesystem
    /// permissions, so granted only to the user-space filesystem server (R2).
    pub const HW_BLOCK: u64       = 1 << 36;
    /// Raw NIC frame access via SYS_NET_TX/RX. Bypasses the network stack, so
    /// granted only to the user-space network daemon (R2 netd).
    pub const HW_NET: u64         = 1 << 37;

    // System capabilities
    pub const SYS_SHUTDOWN: u64   = 1 << 40;
    pub const SYS_SET_TIME: u64   = 1 << 41;
    pub const SYS_MODULE: u64     = 1 << 42;
    pub const SYS_AUDIT: u64      = 1 << 43;
    pub const SYS_SETUID: u64     = 1 << 44;
    
    // Network capabilities
    pub const NET_RAW: u64        = 1 << 48;
    pub const NET_BIND: u64       = 1 << 49;
    pub const NET_CONNECT: u64    = 1 << 50;
    // Network metadata/reconnaissance (interfaces, ARP cache, routes) and socket
    // allocation. NOT in USER_DEFAULT — granted only to the specific net tool
    // binaries via `extra_caps_for_path`, and NON_INHERITABLE so a tool's children
    // don't get ambient network authority.
    pub const NET_DIAG: u64       = 1 << 51;
    pub const NET_CREATE: u64     = 1 << 52;
    // Administer the link: bring interfaces up/down, trigger DHCP renew. Granted
    // only to the compositor (tray Wi-Fi toggle), the settings app (network
    // panel), and `ifconfig`. NON_INHERITABLE — children don't get link authority.
    pub const NET_ADMIN: u64      = 1 << 53;
    
    /// Server-authority capabilities a child must NOT inherit from its parent.
    /// These are explicit grants to specific system services (the compositor's
    /// display/input authority, a driver's hardware access), never ambient
    /// privileges that should flow to every spawned child. `inherit()` strips
    /// these so e.g. the compositor's children cannot map the framebuffer.
    pub const NON_INHERITABLE: u64 =
        Self::DISPLAY_SERVER | Self::INPUT_SERVER | Self::SHELL_BRIDGE | Self::LOGIN_AGENT |
        Self::NET_DIAG | Self::NET_CREATE | Self::NET_ADMIN |
        Self::HW_IO_PORT | Self::HW_INTERRUPT | Self::HW_DMA | Self::HW_ENUM |
        // Raw data-plane authority: HW_BLOCK bypasses the FS (raw disk sectors) and
        // HW_NET bypasses the network stack (raw NIC frames). These are explicit
        // grants to specific services (fsd/netd via `extra_caps_for_path`), never
        // ambient privileges — a spawned child must NOT inherit them, and (since this
        // set is also the "not ambient to root" set in `has_capability`) a root
        // process must hold them explicitly rather than getting them for free.
        Self::HW_BLOCK | Self::HW_NET;

    /// No capabilities
    pub const NONE: Capability = Capability(0);
    
    /// All capabilities (kernel only)
    pub const ALL: Capability = Capability(u64::MAX);
    
    /// Standard user capabilities
    pub const USER_DEFAULT: Capability = Capability(
        Self::MEM_READ | Self::MEM_WRITE | Self::MEM_ALLOC |
        Self::FS_READ | Self::FS_WRITE | Self::FS_CREATE | Self::FS_EXEC |
        Self::PROC_CREATE |
        Self::IPC_SEND | Self::IPC_RECV |
        Self::NET_CONNECT
    );
    
    /// Service capabilities
    pub const SERVICE_DEFAULT: Capability = Capability(
        Self::USER_DEFAULT.0 |
        Self::PROC_CREATE | Self::IPC_CREATE_CHAN |
        Self::NET_BIND
    );

    /// Userspace driver capabilities.  Drivers can own devices through the
    /// driver manager ABI but still do not receive kernel memory access.
    pub const DRIVER_DEFAULT: Capability = Capability(
        Self::SERVICE_DEFAULT.0 |
        Self::HW_IO_PORT | Self::HW_INTERRUPT | Self::HW_ENUM |
        Self::SYS_AUDIT
    );

    /// Guest role: read-only, sandboxed. Can render + interact but not modify the
    /// filesystem, spawn processes, or use the network.
    pub const GUEST_DEFAULT: Capability = Capability(
        Self::MEM_READ | Self::MEM_WRITE | Self::MEM_ALLOC |
        Self::FS_READ |
        Self::IPC_SEND | Self::IPC_RECV
    );

    /// Admin role: a normal user plus system-administration powers — but NOT the
    /// server-authority caps (display/input/shell bridge) or kernel-only caps
    /// (module load). Those stay explicit per-binary grants, never role-ambient.
    pub const ADMIN_DEFAULT: Capability = Capability(
        Self::USER_DEFAULT.0 |
        Self::FS_DELETE | Self::FS_CHOWN | Self::FS_MOUNT |
        Self::PROC_KILL | Self::PROC_SIGNAL | Self::PROC_SCHED |
        Self::NET_BIND |
        Self::SYS_SET_TIME | Self::SYS_AUDIT | Self::SYS_SETUID
    );

    /// The capability set a user's **role** (login privilege) grants. This is the
    /// core of role-based access control: a process running as a logged-in user
    /// gets exactly its role's powers — Guest < User < Admin < Root — rather than
    /// a one-size-fits-all default. Per-binary `extra_caps_for_path` grants layer
    /// on top for specific trusted binaries.
    pub fn for_privilege(p: crate::kernel::users::Privilege) -> Capability {
        use crate::kernel::users::Privilege;
        match p {
            Privilege::Guest => Self::GUEST_DEFAULT,
            Privilege::User => Self::USER_DEFAULT,
            Privilege::Admin => Self::ADMIN_DEFAULT,
            Privilege::Root => Self::ALL,
        }
    }
    
    /// Create new capability set
    pub const fn new(flags: u64) -> Self {
        Capability(flags)
    }
    
    /// Check if capability has a specific permission
    #[inline]
    pub fn has(self, perm: u64) -> bool {
        (self.0 & perm) == perm
    }
    
    /// Add a capability
    #[inline]
    pub fn grant(self, perm: u64) -> Self {
        Capability(self.0 | perm)
    }
    
    /// Remove a capability
    #[inline]
    pub fn revoke(self, perm: u64) -> Self {
        Capability(self.0 & !perm)
    }
    
    /// Intersect with another capability (AND)
    #[inline]
    pub fn intersect(self, other: Capability) -> Self {
        Capability(self.0 & other.0)
    }
    
    /// Union with another capability (OR)
    #[inline]
    pub fn union(self, other: Capability) -> Self {
        Capability(self.0 | other.0)
    }
    
    /// Get raw bits
    pub fn bits(self) -> u64 {
        self.0
    }
}

/// Per-binary capability grants: the extra "server authority" capabilities a
/// specific trusted binary receives *on top of* its base (inherited or default)
/// capability set, keyed by its install path. This is how the compositor gets its
/// display/input authority and the terminal gets the shell bridge, without those
/// powers being ambient (they are `NON_INHERITABLE`, so a child does not get them
/// just by being spawned — only by being *this binary*).
///
/// Consulted at every process-context registration point (`elf::create_process`,
/// `register_inherited` for spawn/exec, and the `serviced` start path), so the
/// grant lands no matter how the process was launched. Returns a bitmask.
/// The minimum **role** a logged-in user must have to launch a given app — the
/// app-permission layer of RBAC. System-administration apps require Admin; the
/// everyday apps require an ordinary User (so a Guest session gets a deliberately
/// limited desktop and cannot start them). Apps not listed default to `User`.
/// Root always satisfies any requirement. Enforced at spawn (`sys_spawn`).
pub fn app_min_role(path: &str) -> crate::kernel::users::Privilege {
    use crate::kernel::users::Privilege;
    match path {
        // System administration: changing settings / managing the system.
        "/Applications/settings" => Privilege::Admin,
        // The desktop agent (icons, file operations on ~/Desktop) runs in
        // every session, guest included.
        "/Applications/desktop" => Privilege::Guest,
        // Everyday apps: any authenticated ordinary user.
        _ => Privilege::User,
    }
}

pub fn extra_caps_for_path(path: &str) -> u64 {
    match path {
        // Compositor owns the tray Wi-Fi toggle: read link state (NET_DIAG) and
        // bring eth0 up/down (NET_ADMIN), on top of its display/input authority.
        "/System/compositor" => {
            Capability::DISPLAY_SERVER | Capability::INPUT_SERVER
                | Capability::NET_DIAG | Capability::NET_ADMIN
                // Start-menu power actions (Shut Down / Restart) call SYS_POWER.
                | Capability::SYS_SHUTDOWN
        }
        "/System/greeter" => Capability::LOGIN_AGENT | Capability::SYS_SHUTDOWN,
        // User-space filesystem server (R2): raw block-device access to drive the
        // on-disk MikroFS itself.
        "/System/Services/fsd" => Capability::HW_BLOCK,
        // R2 FS test client: needs FS_DELETE to exercise unlink() through fsd
        // (SERVICE_DEFAULT grants read/write/create but not delete).
        "/System/Services/fstest" => Capability::FS_DELETE,
        // User-space network daemon (R2 netd): raw NIC frame access via SYS_NET_*,
        // port I/O (HW_IO_PORT) to enumerate PCI and discover its NIC, and HW_INTERRUPT
        // to wait on IRQ→message events (R6) — toward owning the NIC RX path.
        "/System/Services/netd" => {
            Capability::HW_NET | Capability::HW_IO_PORT | Capability::HW_INTERRUPT
        }
        "/Applications/terminal" => Capability::SHELL_BRIDGE,
        // Settings app hosts the Network panel: read link state + administer it.
        "/Applications/settings" => Capability::NET_DIAG | Capability::NET_ADMIN,
        // Network diagnostic ELF tools: read interfaces / ARP cache / routes.
        // `ifconfig` also administers the link (up/down/renew).
        "/System/bin/ifconfig" => Capability::NET_DIAG | Capability::NET_ADMIN,
        "/System/bin/netstat" | "/System/bin/arp" => Capability::NET_DIAG,
        // `route add/del` and `fw` edit the routing table / inbound packet filter.
        "/System/bin/route" | "/System/bin/fw" => Capability::NET_DIAG | Capability::NET_ADMIN,
        // Network client ELF tools: allocate sockets (connect is in USER_DEFAULT).
        // curl/wget resolve + open TCP; keychain only touches the filesystem.
        "/System/bin/httpget" | "/System/bin/udptest" | "/System/bin/curl" | "/System/bin/wget" => Capability::NET_CREATE,
        // TLS 1.3 handshake inspector (same socket needs as httpget).
        "/System/bin/tlsdemo" => Capability::NET_CREATE,
        // netcat: TCP client sockets, and `nc -l` binds/listens (server side).
        "/System/bin/nc" => Capability::NET_CREATE | Capability::NET_BIND,
        // traceroute: UDP probe sockets with IP_TTL (connect/sendto is USER_DEFAULT).
        "/System/bin/traceroute" => Capability::NET_CREATE,
        _ => 0,
    }
}

// ============================================================
// Security Context - Per-process security state
// ============================================================

/// User ID
pub type UserId = u32;
/// Group ID
pub type GroupId = u32;

/// Security context attached to each process
#[derive(Debug, Clone)]
pub struct SecurityContext {
    /// Process ID
    pub pid: ProcessId,
    /// Real user ID (who started the process)
    pub uid: UserId,
    /// Effective user ID (for permission checks)
    pub euid: UserId,
    /// Saved user ID (for setuid programs)
    pub suid: UserId,
    /// Real group ID
    pub gid: GroupId,
    /// Effective group ID
    pub egid: GroupId,
    /// Supplementary groups
    pub groups: Vec<GroupId>,
    /// Privilege ring
    pub ring: Ring,
    /// Capability set
    pub capabilities: Capability,
    /// Is this a privileged (root) process?
    pub privileged: bool,
    /// Security label (for mandatory access control)
    pub label: SecurityLabel,
}

impl SecurityContext {
    /// Create kernel security context (all privileges)
    pub fn kernel() -> Self {
        SecurityContext {
            pid: 0,
            uid: 0,
            euid: 0,
            suid: 0,
            gid: 0,
            egid: 0,
            groups: Vec::new(),
            ring: Ring::Kernel,
            capabilities: Capability::ALL,
            privileged: true,
            label: SecurityLabel::System,
        }
    }
    
    /// Create user security context
    pub fn user(pid: ProcessId, uid: UserId, gid: GroupId) -> Self {
        SecurityContext {
            pid,
            uid,
            euid: uid,
            suid: uid,
            gid,
            egid: gid,
            groups: Vec::new(),
            ring: Ring::User,
            capabilities: Capability::USER_DEFAULT,
            privileged: uid == 0,
            label: SecurityLabel::User,
        }
    }
    
    /// Derive a child context that **inherits the parent's identity** — uid/gid
    /// (real+effective+saved), supplementary groups, capability set, MAC label,
    /// and privilege flag — with the child's own pid and Ring::User. Used by
    /// `spawn`/`exec` so a child can never gain privileges the parent lacked. A
    /// non-root parent therefore produces a non-root child (the old code hardcoded
    /// uid/gid 0, silently making every spawned process root).
    pub fn inherit(parent: &SecurityContext, child_pid: ProcessId) -> Self {
        SecurityContext {
            pid: child_pid,
            uid: parent.uid,
            euid: parent.euid,
            suid: parent.suid,
            gid: parent.gid,
            egid: parent.egid,
            groups: parent.groups.clone(),
            ring: Ring::User,
            // Strip server-authority caps so a spawned child cannot inherit, e.g.,
            // the compositor's framebuffer/input authority or a driver's I/O ports.
            capabilities: parent.capabilities.revoke(Capability::NON_INHERITABLE),
            privileged: parent.privileged,
            label: parent.label,
        }
    }

    /// Create service security context
    pub fn service(pid: ProcessId, _name: &str) -> Self {
        SecurityContext {
            pid,
            uid: 1, // system user
            euid: 1,
            suid: 1,
            gid: 1,
            egid: 1,
            groups: Vec::new(),
            ring: Ring::Service,
            capabilities: Capability::SERVICE_DEFAULT,
            privileged: false,
            label: SecurityLabel::Service,
        }
    }

    /// Create userspace driver security context.
    pub fn driver(pid: ProcessId, name: &str) -> Self {
        let mut ctx = Self::service(pid, name);
        ctx.ring = Ring::Driver;
        ctx.capabilities = Capability::DRIVER_DEFAULT;
        ctx.label = SecurityLabel::Service;
        ctx
    }
    
    /// Check if context has a capability
    #[inline]
    pub fn has_capability(&self, cap: u64) -> bool {
        // Server-authority capabilities (framebuffer/input display, shell bridge,
        // network metadata/socket creation, raw hardware) are NEVER granted
        // ambiently by root privilege — they must be held *explicitly*, even by
        // uid 0. This is what makes the per-binary capability gates (1.1/1.2/3.x)
        // actually enforce against the GUI processes, which currently run as root.
        // A root process keeps its standard ambient powers (fs/proc/mem/ipc/etc.)
        // but cannot, say, map the framebuffer unless it is the compositor.
        if cap & Capability::NON_INHERITABLE != 0 {
            return self.capabilities.has(cap);
        }
        self.privileged || self.capabilities.has(cap)
    }
    
    /// Check if this context can access another's resources
    pub fn can_access(&self, target: &SecurityContext) -> bool {
        // Kernel can access everything
        if self.ring == Ring::Kernel {
            return true;
        }
        
        // Check ring level
        if !self.ring.can_access(target.ring) {
            return false;
        }
        
        // Check user/group
        if self.privileged || self.euid == target.uid || self.egid == target.gid {
            return true;
        }
        
        // Check supplementary groups
        self.groups.contains(&target.gid)
    }
}

// ============================================================
// Security Labels (Mandatory Access Control)
// ============================================================

/// Security labels for mandatory access control
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum SecurityLabel {
    /// System/kernel resources
    System = 0,
    /// Trusted services
    Service = 1,
    /// Normal user processes
    User = 2,
    /// Untrusted/sandboxed
    Sandbox = 3,
}

// ============================================================
// Access Control
// ============================================================

/// Resource access mode
#[derive(Debug, Clone, Copy)]
pub struct AccessMode(u8);

impl AccessMode {
    pub const READ: u8 = 0b001;
    pub const WRITE: u8 = 0b010;
    pub const EXEC: u8 = 0b100;
    
    pub const NONE: AccessMode = AccessMode(0);
    pub const R: AccessMode = AccessMode(Self::READ);
    pub const W: AccessMode = AccessMode(Self::WRITE);
    pub const X: AccessMode = AccessMode(Self::EXEC);
    pub const RW: AccessMode = AccessMode(Self::READ | Self::WRITE);
    pub const RX: AccessMode = AccessMode(Self::READ | Self::EXEC);
    pub const RWX: AccessMode = AccessMode(Self::READ | Self::WRITE | Self::EXEC);
    
    pub fn can_read(self) -> bool { (self.0 & Self::READ) != 0 }
    pub fn can_write(self) -> bool { (self.0 & Self::WRITE) != 0 }
    pub fn can_exec(self) -> bool { (self.0 & Self::EXEC) != 0 }
}

/// File permissions (Unix-style)
#[derive(Debug, Clone, Copy)]
pub struct FilePermissions {
    /// Owner permissions
    pub owner: AccessMode,
    /// Group permissions
    pub group: AccessMode,
    /// Other permissions
    pub other: AccessMode,
    /// Owner user ID
    pub uid: UserId,
    /// Owner group ID
    pub gid: GroupId,
}

impl FilePermissions {
    /// Default file permissions (rw-r--r--)
    pub const DEFAULT_FILE: FilePermissions = FilePermissions {
        owner: AccessMode::RW,
        group: AccessMode::R,
        other: AccessMode::R,
        uid: 0,
        gid: 0,
    };
    
    /// Default directory permissions (rwxr-xr-x)
    pub const DEFAULT_DIR: FilePermissions = FilePermissions {
        owner: AccessMode::RWX,
        group: AccessMode::RX,
        other: AccessMode::RX,
        uid: 0,
        gid: 0,
    };
    
    /// Check if context can access with given mode
    pub fn check_access(&self, ctx: &SecurityContext, mode: AccessMode) -> bool {
        // Privileged users can do anything
        if ctx.privileged {
            return true;
        }
        
        let effective = if ctx.euid == self.uid {
            self.owner
        } else if ctx.egid == self.gid || ctx.groups.contains(&self.gid) {
            self.group
        } else {
            self.other
        };
        
        (effective.0 & mode.0) == mode.0
    }
}

// ============================================================
// Security Manager
// ============================================================

/// Security audit event
#[derive(Debug, Clone)]
pub struct AuditEvent {
    /// Timestamp (ticks)
    pub timestamp: u64,
    /// Process ID
    pub pid: ProcessId,
    /// User ID
    pub uid: UserId,
    /// Event type
    pub event_type: AuditEventType,
    /// Success/failure
    pub success: bool,
    /// Additional info
    pub details: String,
}

#[derive(Debug, Clone, Copy)]
pub enum AuditEventType {
    ProcessCreate,
    ProcessExit,
    FileOpen,
    FileCreate,
    FileDelete,
    PermissionDenied,
    CapabilityUse,
    PrivilegeEscalation,
    LoginAttempt,
    SystemCall,
}

/// Security manager - central security enforcement
pub struct SecurityManager {
    /// Security contexts by process ID
    contexts: BTreeMap<ProcessId, SecurityContext>,
    /// Audit log
    audit_log: Vec<AuditEvent>,
    /// Audit log max size
    audit_max_size: usize,
    /// Security violation counter
    violations: AtomicU64,
}

impl SecurityManager {
    pub const fn new() -> Self {
        SecurityManager {
            contexts: BTreeMap::new(),
            audit_log: Vec::new(),
            audit_max_size: 1000,
            violations: AtomicU64::new(0),
        }
    }
    
    /// Register a new process security context
    pub fn register_process(&mut self, ctx: SecurityContext) {
        let pid = ctx.pid;
        self.audit(AuditEvent {
            timestamp: crate::kernel::interrupts::get_ticks(),
            pid,
            uid: ctx.uid,
            event_type: AuditEventType::ProcessCreate,
            success: true,
            details: String::new(),
        });
        self.contexts.insert(pid, ctx);
        bump_security_gen(); // R4: invalidate per-CPU cap caches
    }

    /// Register a spawned child that inherits its parent's identity + capability
    /// set (see [`SecurityContext::inherit`]), then layers on the per-binary
    /// capability grant for `child_path` (e.g. the terminal's `SHELL_BRIDGE`). If
    /// the parent has no context (shouldn't happen for a real Ring-3 caller), fall
    /// back to a *least-privilege* non-root user context rather than root.
    pub fn register_inherited(&mut self, parent_pid: ProcessId, child_pid: ProcessId, child_path: &str) {
        let mut child = match self.contexts.get(&parent_pid) {
            Some(parent) => SecurityContext::inherit(parent, child_pid),
            None => {
                // 65534 = the conventional "nobody" uid: a real, unprivileged
                // identity, never root.
                let mut ctx = SecurityContext::user(child_pid, 65534, 65534);
                ctx.privileged = false;
                ctx
            }
        };
        // Non-root GUI identity + RBAC: a `/apps/*` program launched by the display
        // server (the privileged compositor) AFTER a real interactive login runs as
        // the *logged-in user*, with exactly that user's ROLE capabilities — Guest
        // gets a read-only sandbox, User gets the normal set, Admin gets admin
        // powers, Root keeps everything. This is what makes filesystem mode bits
        // and per-role limits actually apply to apps (root would bypass them all).
        // System services (`/system`, `/services`) keep their service identity, and
        // pre-login (no session) this is a no-op. The compositor's server-authority
        // caps are NON_INHERITABLE so they never reach the app regardless.
        let parent_has_display = self
            .contexts
            .get(&parent_pid)
            .map(|p| p.capabilities.has(Capability::DISPLAY_SERVER))
            .unwrap_or(false);
        if parent_has_display && child_path.starts_with("/Applications/") {
            if let Some((uid, gid, role)) = crate::kernel::users::authenticated_identity() {
                child.uid = uid;
                child.euid = uid;
                child.suid = uid;
                child.gid = gid;
                child.egid = gid;
                child.privileged = matches!(role, crate::kernel::users::Privilege::Root);
                // Replace the inherited (compositor) caps with the user's role caps;
                // per-binary extras (e.g. the terminal's shell bridge) layer on below.
                child.capabilities = Capability::for_privilege(role);
            }
        }
        child.capabilities = child.capabilities.grant(extra_caps_for_path(child_path));
        self.register_process(child);
    }
    
    /// Remove process security context
    pub fn unregister_process(&mut self, pid: ProcessId) {
        if let Some(ctx) = self.contexts.remove(&pid) {
            self.audit(AuditEvent {
                timestamp: crate::kernel::interrupts::get_ticks(),
                pid,
                uid: ctx.uid,
                event_type: AuditEventType::ProcessExit,
                success: true,
                details: String::new(),
            });
        }
        bump_security_gen(); // R4: invalidate per-CPU cap caches
    }

    /// Get security context for a process
    pub fn get_context(&self, pid: ProcessId) -> Option<&SecurityContext> {
        self.contexts.get(&pid)
    }

    /// Get mutable security context. Conservatively invalidates the per-CPU cap
    /// caches (R4): the caller may change capabilities/privilege/uid through the
    /// returned reference, and over-invalidation is always safe.
    pub fn get_context_mut(&mut self, pid: ProcessId) -> Option<&mut SecurityContext> {
        bump_security_gen();
        self.contexts.get_mut(&pid)
    }
    
    /// Check if process has capability
    pub fn check_capability(&self, pid: ProcessId, cap: u64) -> bool {
        if let Some(ctx) = self.contexts.get(&pid) {
            ctx.has_capability(cap)
        } else {
            false
        }
    }

    /// The process's **effective** capability bitmask as a single `u64` (R4): the
    /// explicit caps, plus — for a privileged (root) context — all *ambient* caps
    /// (everything except the `NON_INHERITABLE` server-authority bits). This is the
    /// closed form of `SecurityContext::has_capability`: for any single cap bit
    /// `c`, `(effective_caps(pid) & c) == c` iff `has_capability(c)`. Cached per-CPU
    /// so the hot `check_permission` path avoids the global `SECURITY` RwLock.
    pub fn effective_caps(&self, pid: ProcessId) -> u64 {
        match self.contexts.get(&pid) {
            Some(ctx) => {
                let mut e = ctx.capabilities.0;
                if ctx.privileged {
                    e |= !Capability::NON_INHERITABLE; // ambient root powers
                }
                e
            }
            None => 0,
        }
    }
    
    /// Record security violation
    pub fn record_violation(&mut self, pid: ProcessId, event_type: AuditEventType, details: String) {
        self.violations.fetch_add(1, Ordering::SeqCst);
        
        let uid = self.contexts.get(&pid).map(|c| c.uid).unwrap_or(u32::MAX);
        self.audit(AuditEvent {
            timestamp: crate::kernel::interrupts::get_ticks(),
            pid,
            uid,
            event_type,
            success: false,
            details,
        });
    }

    /// Record an explicit audit event.
    pub fn record_event(
        &mut self,
        pid: ProcessId,
        uid: UserId,
        event_type: AuditEventType,
        success: bool,
        details: String,
    ) {
        if !success {
            self.violations.fetch_add(1, Ordering::SeqCst);
        }
        self.audit(AuditEvent {
            timestamp: crate::kernel::interrupts::get_ticks(),
            pid,
            uid,
            event_type,
            success,
            details,
        });
    }
    
    /// Add audit event
    fn audit(&mut self, event: AuditEvent) {
        if self.audit_log.len() >= self.audit_max_size {
            self.audit_log.remove(0);
        }
        self.audit_log.push(event);
    }
    
    /// Get audit log
    pub fn get_audit_log(&self) -> &[AuditEvent] {
        &self.audit_log
    }
    
    /// Get violation count
    pub fn violation_count(&self) -> u64 {
        self.violations.load(Ordering::SeqCst)
    }
}

lazy_static! {
    /// Global security manager
    pub static ref SECURITY: RwLock<SecurityManager> = RwLock::new(SecurityManager::new());
}

// ============================================================
// Security Enforcement Functions
// ============================================================

/// Check if current process can perform an action
/// Non-auditing capability predicate. Use this when *testing* whether some
/// (possibly other) process holds a capability as part of an ACL decision — it
/// returns a plain bool and does NOT record an audit denial (unlike
/// `check_permission`, which audits every refusal of the *calling* process).
// ── R4: per-CPU capability cache (avoid the SECURITY RwLock on the hot path) ──
// Every gated syscall calls check_permission, which used to take the global SECURITY
// read-lock. Instead each CPU caches the effective-cap bitmask of the last pid it
// checked, validated against a global generation counter. A capability change (any
// register/inherit/unregister/get_context_mut) bumps the generation, which lazily
// invalidates every CPU's cache (over-invalidation is always safe — it only forces a
// reload). The cache is read with interrupts disabled, so a same-CPU preemption can't
// observe a torn slot; cross-CPU never touches the same slot (indexed by cpu_index()).
use core::sync::atomic::AtomicU64 as CapAtomicU64;

static SECURITY_GEN: CapAtomicU64 = CapAtomicU64::new(1); // 0 = "empty slot", so start at 1
const CAP_CACHE_CPUS: usize = 8; // gdt::MAX_CPUS
// 4-way set per CPU: holds the current process **and** the few other pids checked
// within one syscall (e.g. the IPC dst in `has_capability(dst, …)`), so the common
// `check_permission(current)` + `has_capability(other)` pattern doesn't thrash a
// single slot. Round-robin replacement on a miss.
const CAP_CACHE_WAYS: usize = 4;

struct CapCacheCpu {
    pid: [CapAtomicU64; CAP_CACHE_WAYS],
    caps: [CapAtomicU64; CAP_CACHE_WAYS],
    gen: [CapAtomicU64; CAP_CACHE_WAYS], // 0 until populated; never matches SECURITY_GEN (>=1)
    victim: CapAtomicU64,                // next way to replace on a miss
}
static CAP_CACHE: [CapCacheCpu; CAP_CACHE_CPUS] = [const {
    CapCacheCpu {
        pid: [const { CapAtomicU64::new(0) }; CAP_CACHE_WAYS],
        caps: [const { CapAtomicU64::new(0) }; CAP_CACHE_WAYS],
        gen: [const { CapAtomicU64::new(0) }; CAP_CACHE_WAYS],
        victim: CapAtomicU64::new(0),
    }
}; CAP_CACHE_CPUS];
static CAP_HITS: CapAtomicU64 = CapAtomicU64::new(0);
static CAP_MISSES: CapAtomicU64 = CapAtomicU64::new(0);

/// Invalidate every CPU's capability cache (called whenever any context's caps,
/// privilege, or membership changes). Lazy: the next check on each CPU reloads.
fn bump_security_gen() {
    SECURITY_GEN.fetch_add(1, Ordering::Release);
}

/// (cache hits, misses) for the capability fast path — heartbeat diagnostics.
pub fn cap_cache_stats() -> (u64, u64) {
    (CAP_HITS.load(Ordering::Relaxed), CAP_MISSES.load(Ordering::Relaxed))
}

/// Effective caps of `pid`, served from the per-CPU 4-way cache when valid, else
/// loaded once under the `SECURITY` read-lock and cached (round-robin replacement).
fn effective_caps_cached(pid: ProcessId) -> u64 {
    let g = SECURITY_GEN.load(Ordering::Acquire);
    x86_64::instructions::interrupts::without_interrupts(|| {
        let cpu = crate::kernel::smp::cpu_index();
        if cpu >= CAP_CACHE_CPUS {
            // Unexpected CPU index — correctness over speed: just take the lock.
            return SECURITY.read().effective_caps(pid);
        }
        let c = &CAP_CACHE[cpu];
        for w in 0..CAP_CACHE_WAYS {
            if c.gen[w].load(Ordering::Relaxed) == g && c.pid[w].load(Ordering::Relaxed) == pid {
                CAP_HITS.fetch_add(1, Ordering::Relaxed);
                return c.caps[w].load(Ordering::Relaxed);
            }
        }
        let caps = SECURITY.read().effective_caps(pid);
        let v = (c.victim.load(Ordering::Relaxed) as usize) % CAP_CACHE_WAYS;
        c.pid[v].store(pid, Ordering::Relaxed);
        c.caps[v].store(caps, Ordering::Relaxed);
        c.gen[v].store(g, Ordering::Relaxed);
        c.victim.store((v as u64) + 1, Ordering::Relaxed);
        CAP_MISSES.fetch_add(1, Ordering::Relaxed);
        caps
    })
}

pub fn has_capability(pid: ProcessId, capability: u64) -> bool {
    (effective_caps_cached(pid) & capability) == capability
}

pub fn check_permission(pid: ProcessId, capability: u64) -> Result<(), SecurityError> {
    if (effective_caps_cached(pid) & capability) == capability {
        Ok(())
    } else {
        // Audit every capability denial (§4): one source of truth for "who was
        // refused what", and the per-pid counter flags repeated probing.
        crate::kernel::audit::record(pid, crate::kernel::audit::AuditEvent::CapabilityDenied(capability));
        Err(SecurityError::PermissionDenied)
    }
}

/// Check file access
pub fn check_file_access(
    pid: ProcessId,
    perms: &FilePermissions,
    mode: AccessMode,
) -> Result<(), SecurityError> {
    let manager = SECURITY.read();
    if let Some(ctx) = manager.get_context(pid) {
        if perms.check_access(ctx, mode) {
            Ok(())
        } else {
            Err(SecurityError::PermissionDenied)
        }
    } else {
        Err(SecurityError::InvalidContext)
    }
}

/// Security errors
#[derive(Debug, Clone, Copy)]
pub enum SecurityError {
    PermissionDenied,
    InvalidContext,
    InvalidCapability,
    AccessViolation,
    PrivilegeRequired,
}

// ============================================================
// Stack Protection
// ============================================================

/// Stack canary for buffer overflow detection
pub struct StackGuard {
    canary: u64,
}

impl StackGuard {
    /// Generate a random-ish canary value
    pub fn new() -> Self {
        // Use ticks + address as pseudo-random seed
        let ticks = crate::kernel::interrupts::get_ticks();
        let canary = ticks.wrapping_mul(0x5851F42D4C957F2D)
            .wrapping_add(0x14057B7EF767814F);
        StackGuard { canary }
    }
    
    /// Check if canary is intact
    #[inline]
    pub fn check(&self, expected: u64) -> bool {
        self.canary == expected
    }
    
    /// Get canary value
    pub fn value(&self) -> u64 {
        self.canary
    }
}

// ============================================================
// Initialization
// ============================================================

/// Initialize security subsystem
pub fn init() {
    let mut manager = SECURITY.write();
    // Register kernel context
    manager.register_process(SecurityContext::kernel());
    crate::serial_println!("[security] Security subsystem initialized");
}
