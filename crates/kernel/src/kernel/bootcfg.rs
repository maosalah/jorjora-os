//! Boot configuration ("kernel command line") and boot-failure recovery.
//!
//! The `bootloader` 0.9 crate passes no command line, so MikroOS takes its
//! boot options from three layers, later layers overriding earlier ones:
//!
//! 1. Built-in defaults ([`BootConfig::default`]).
//! 2. A compile-time command line: the `MIKRO_BOOT_CMDLINE` environment
//!    variable at kernel build time, e.g.
//!    `MIKRO_BOOT_CMDLINE="loglevel=4 smp=off" cargo bootimage`.
//!    On aarch64 the device tree's `/chosen/bootargs` (QEMU `-append`)
//!    follows it ([`set_platform_cmdline`]).
//!    Then, on a UEFI boot,, the loader's command line (`\MIKRO\CMDLINE` on the
//!    ESP, `kernel::handoff`) is applied next; picking "Recovery mode" in the
//!    loader's menu forces safe mode (like the failure counter below).
//! 3. `/etc/boot.conf` on the persistent MikroFS root, read right after the
//!    root is mounted (one `key = value` per line, `#` comments).
//!
//! Keys: `loglevel` (0-7), `safe_mode`, `smp`, `net` (on/off), `init`
//! (absolute path of the first user process), `services.disable` /
//! `services.enable` (comma-separated service names), `boot.max_failures`,
//! `shutdown.timeout` (seconds of SIGTERM grace, default 5), `console.serial`
//! (login TTY on COM1, default on).
//! See docs/boot.md.
//!
//! Boot recovery: `/etc/boot.state` holds a counter of boots that started but
//! never reached the "desktop ready" milestone (the compositor registering the
//! `display` service). It is incremented as soon as the root is mounted and
//! cleared at the milestone (and on a clean shutdown/reboot). When it reaches
//! `boot.max_failures` the kernel boots in **safe mode**: `/etc/boot.conf` is
//! ignored, SMP and the NIC/DHCP are skipped, and optional services (netd,
//! fstest, anything in `services.disable`) are not autostarted.

use alloc::string::{String, ToString};
use alloc::vec::Vec;
use core::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use spin::Mutex;

/// VFS path of the boot configuration file.
pub const CONF_PATH: &str = "/etc/boot.conf";
/// VFS / MikroFS paths of the boot-attempt counter.
const STATE_PATH: &str = "/etc/boot.state";
const STATE_DISK: &str = "etc/boot.state";
/// Fixed record size, so rewriting the counter never grows the file (MikroFS
/// rewrites same-size files in place instead of allocating new sectors).
const STATE_LEN: usize = 32;

/// Compile-time default command line.
const BUILTIN_CMDLINE: &str = match option_env!("MIKRO_BOOT_CMDLINE") {
    Some(s) => s,
    None => "",
};

/// Command line the platform firmware passed (aarch64: the device tree's
/// `/chosen/bootargs`), applied right after [`BUILTIN_CMDLINE`].
static PLATFORM_CMDLINE: Mutex<&'static str> = Mutex::new("");

/// Record the firmware command line (arch entry code, before [`load`]).
pub fn set_platform_cmdline(line: &'static str) {
    *PLATFORM_CMDLINE.lock() = line;
}

/// Services that are never started in safe mode.
const OPTIONAL_SERVICES: &[&str] = &["netd", "fstest"];

#[derive(Clone, Debug)]
pub struct BootConfig {
    /// Highest klog level echoed to the serial console (0 emerg .. 7 debug).
    pub loglevel: u8,
    pub safe_mode: bool,
    /// Safe mode was forced by the failed-boot counter (not by config).
    pub safe_mode_auto: bool,
    pub smp: bool,
    pub net: bool,
    pub init: String,
    pub services_disable: Vec<String>,
    pub services_enable: Vec<String>,
    pub max_failures: u32,
    /// Grace period (s) for user processes and services to exit on shutdown
    /// before they are killed (`shutdown.timeout`).
    pub shutdown_timeout: u32,
    /// Interactive login TTY on COM1 (`console.serial`).
    pub serial_console: bool,
    /// True if /etc/boot.conf was found and applied.
    pub from_file: bool,
}

impl Default for BootConfig {
    fn default() -> Self {
        BootConfig {
            loglevel: 6, // info; 7 adds the 5 s heartbeat + FS bookkeeping chatter
            safe_mode: false,
            safe_mode_auto: false,
            smp: true,
            net: true,
            init: "/init".to_string(),
            services_disable: Vec::new(),
            services_enable: Vec::new(),
            max_failures: 3,
            shutdown_timeout: 5,
            serial_console: true,
            from_file: false,
        }
    }
}

static CONFIG: Mutex<Option<BootConfig>> = Mutex::new(None);
/// Boots (including this one) that have not reached the desktop milestone.
static ATTEMPTS: AtomicU32 = AtomicU32::new(0);
static MILESTONE: AtomicBool = AtomicBool::new(false);
static PERSIST: AtomicBool = AtomicBool::new(false);

fn parse_bool(v: &str) -> Option<bool> {
    match v {
        "1" | "on" | "yes" | "true" | "enable" | "enabled" => Some(true),
        "0" | "off" | "no" | "false" | "disable" | "disabled" => Some(false),
        _ => None,
    }
}

fn parse_list(v: &str) -> Vec<String> {
    v.split(',').map(|s| s.trim()).filter(|s| !s.is_empty()).map(|s| s.to_string()).collect()
}

impl BootConfig {
    /// Apply one `key=value` pair; returns false (and logs) if it is invalid.
    fn apply(&mut self, key: &str, val: &str, origin: &str) -> bool {
        let ok = match key {
            "loglevel" => match val.parse::<u8>() {
                Ok(n) if n <= 7 => { self.loglevel = n; true }
                _ => false,
            },
            "safe_mode" | "safemode" => parse_bool(val).map(|b| self.safe_mode = b).is_some(),
            "smp" => parse_bool(val).map(|b| self.smp = b).is_some(),
            "net" => parse_bool(val).map(|b| self.net = b).is_some(),
            "init" => {
                // Absolute, no "..", bounded; must exist when used (checked at launch).
                if val.starts_with('/') && !val.contains("..") && val.len() < 128 {
                    self.init = val.to_string();
                    true
                } else {
                    false
                }
            }
            "services.disable" => { self.services_disable = parse_list(val); true }
            "services.enable" => { self.services_enable = parse_list(val); true }
            "shutdown.timeout" => match val.parse::<u32>() {
                Ok(n) if n <= 120 => { self.shutdown_timeout = n; true }
                _ => false,
            },
            "console.serial" => parse_bool(val).map(|b| self.serial_console = b).is_some(),
            "boot.max_failures" => match val.parse::<u32>() {
                Ok(n) if (1..=100).contains(&n) => { self.max_failures = n; true }
                _ => false,
            },
            _ => false,
        };
        if !ok {
            crate::serial_println!("[boot] {}: ignoring invalid option '{}={}'", origin, key, val);
        }
        ok
    }

    /// Parse whitespace-separated `key=value` tokens (a command line).
    fn apply_cmdline(&mut self, line: &str, origin: &str) {
        for tok in line.split_whitespace() {
            match tok.split_once('=') {
                Some((k, v)) => { self.apply(k.trim(), v.trim(), origin); }
                None => { self.apply(tok, "1", origin); } // bare flag: `safe_mode`
            }
        }
    }

    /// Parse a config file: one `key = value` per line, `#` comments.
    fn apply_file(&mut self, text: &str, origin: &str) {
        for raw in text.lines() {
            let line = raw.split('#').next().unwrap_or("").trim();
            if line.is_empty() {
                continue;
            }
            match line.split_once('=') {
                Some((k, v)) => { self.apply(k.trim(), v.trim(), origin); }
                None => { self.apply(line, "1", origin); }
            }
        }
    }
}

/// Configuration in force (defaults before [`load`]).
pub fn get() -> BootConfig {
    CONFIG.lock().clone().unwrap_or_default()
}

pub fn safe_mode() -> bool { get().safe_mode }
pub fn smp_enabled() -> bool { get().smp }
pub fn net_enabled() -> bool { get().net }
pub fn init_path() -> String { get().init }
pub fn shutdown_timeout_secs() -> u32 { get().shutdown_timeout }
pub fn serial_console_enabled() -> bool { get().serial_console }
pub fn boot_attempts() -> u32 { ATTEMPTS.load(Ordering::Relaxed) }

// ── Boot-attempt counter ─────────────────────────────────────────────────────

fn read_attempts() -> u32 {
    use crate::servers::mikrofs;
    let bytes = match mikrofs::read_file(STATE_DISK) {
        Ok(b) => b,
        Err(_) => return 0,
    };
    let text = core::str::from_utf8(&bytes).unwrap_or("");
    for line in text.lines() {
        if let Some(v) = line.trim().strip_prefix("attempts=") {
            return v.trim().parse().unwrap_or(0);
        }
    }
    0
}

fn write_attempts(n: u32) {
    if !PERSIST.load(Ordering::Relaxed) {
        return;
    }
    let mut rec = [b' '; STATE_LEN];
    let s = alloc::format!("attempts={}", n);
    let len = s.len().min(STATE_LEN - 1);
    rec[..len].copy_from_slice(&s.as_bytes()[..len]);
    rec[STATE_LEN - 1] = b'\n';

    use crate::servers::mikrofs;
    if !mikrofs::exists("etc") {
        let _ = mikrofs::create_dir("etc");
    }
    if !mikrofs::exists(STATE_DISK) {
        let _ = mikrofs::create_file(STATE_DISK);
    }
    if let Err(e) = mikrofs::write_file(STATE_DISK, &rec) {
        crate::serial_println!("[boot] could not persist boot counter: {}", e);
    }
    let mut fs = crate::servers::filesystem::FILESYSTEM.lock();
    let _ = fs.create_dir_all("/etc");
    if fs.write_file(STATE_PATH, &rec).is_ok() {
        let _ = fs.set_mode(STATE_PATH, 0o644);
        let _ = fs.set_owner(STATE_PATH, 0, 0);
    }
}

// ── Load ─────────────────────────────────────────────────────────────────────

/// Build the boot configuration. Call once, right after the persistent root is
/// mounted (`persistent` = MikroFS is up, so /etc/boot.conf and the counter
/// can be read and the counter can be written). Logs the result.
pub fn load(persistent: bool) {
    PERSIST.store(persistent, Ordering::Relaxed);
    if !self_test() {
        crate::serial_println!("[boot] WARNING: boot.conf parser self-test failed");
    }

    let mut cfg = BootConfig::default();
    if !BUILTIN_CMDLINE.is_empty() {
        crate::serial_println!("[boot] built-in cmdline: \"{}\"", BUILTIN_CMDLINE);
        cfg.apply_cmdline(BUILTIN_CMDLINE, "built-in cmdline");
    }
    let platform_cmdline = *PLATFORM_CMDLINE.lock();
    if !platform_cmdline.is_empty() {
        crate::serial_println!("[boot] firmware cmdline: \"{}\"", platform_cmdline);
        cfg.apply_cmdline(platform_cmdline, "firmware cmdline");
    }
    // UEFI boot: the loader's command line (\MIKRO\CMDLINE on the ESP)
    // comes after the built-in defaults and before /etc/boot.conf; its
    // "Recovery mode" entry forces safe mode (`kernel::handoff`).
    let recovery = crate::kernel::handoff::recovery();
    if let Some(h) = crate::kernel::handoff::get() {
        let line = h.cmdline_str();
        if !line.is_empty() {
            crate::serial_println!("[boot] UEFI loader cmdline: \"{}\"", line);
            cfg.apply_cmdline(line, "UEFI loader cmdline");
        }
    }

    // Read /etc/boot.conf (hydrated into the VFS by the root mount). MikroFS
    // rehydration can lose ownership bits, so re-assert root:root 0644 first —
    // only root may change how the machine boots.
    let file = {
        let mut fs = crate::servers::filesystem::FILESYSTEM.lock();
        if fs.exists(CONF_PATH) {
            let _ = fs.set_mode(CONF_PATH, 0o644);
            let _ = fs.set_owner(CONF_PATH, 0, 0);
        }
        fs.read_file(CONF_PATH).ok().map(|b| String::from_utf8_lossy(b).into_owned())
    };

    // Failed-boot counter (needs the persistent root).
    let prior = if persistent { read_attempts() } else { 0 };
    let builtin_max = cfg.max_failures;

    let mut file_cfg = cfg.clone();
    if let Some(text) = file.as_deref() {
        file_cfg.apply_file(text, CONF_PATH);
        file_cfg.from_file = true;
    }
    // The threshold itself may come from boot.conf; a broken boot.conf is
    // exactly what safe mode protects against, so never let it disable that.
    // boot.conf may tune the threshold but not push it past 10 (unless the
    // built-in cmdline already did).
    let max = file_cfg.max_failures.min(builtin_max.max(10));

    if recovery {
        crate::serial_println!(
            "[boot] SAFE MODE: recovery boot requested by the UEFI loader; ignoring {} and starting only essential services",
            CONF_PATH
        );
        cfg.safe_mode = true;
    } else if persistent && prior >= max {
        crate::serial_println!(
            "[boot] SAFE MODE: the previous {} boot(s) never reached the desktop (limit {}); \
             ignoring {} and starting only essential services",
            prior, max, CONF_PATH
        );
        cfg.safe_mode = true;
        cfg.safe_mode_auto = true;
    } else {
        cfg = file_cfg;
        if file.is_some() {
            crate::serial_println!("[boot] applied {}", CONF_PATH);
        } else {
            crate::serial_println!("[boot] no {}; using built-in defaults", CONF_PATH);
        }
    }
    cfg.max_failures = max;

    if cfg.safe_mode {
        cfg.smp = false;
        cfg.net = false;
        cfg.init = "/init".to_string();
        cfg.services_enable.clear();
        for s in OPTIONAL_SERVICES {
            if !cfg.services_disable.iter().any(|d| d == s) {
                cfg.services_disable.push((*s).to_string());
            }
        }
    }

    // Without the in-kernel NIC bring-up the Ring-3 network daemon has nothing
    // to drive either.
    if !cfg.net && !cfg.services_disable.iter().any(|d| d == "netd") {
        cfg.services_disable.push("netd".to_string());
    }

    let attempts = prior.saturating_add(1);
    ATTEMPTS.store(attempts, Ordering::Relaxed);
    if persistent {
        write_attempts(attempts);
    }

    crate::kernel::klog::set_console_level(cfg.loglevel);
    crate::serial_println!(
        "[boot] config: loglevel={} safe_mode={}{} smp={} net={} init={} disable=[{}] enable=[{}] \
         boot_attempt={}/{}{}",
        cfg.loglevel, cfg.safe_mode, if cfg.safe_mode_auto { "(auto)" } else { "" },
        if cfg.smp { "on" } else { "off" }, if cfg.net { "on" } else { "off" },
        cfg.init, cfg.services_disable.join(","), cfg.services_enable.join(","),
        attempts, cfg.max_failures,
        if persistent { "" } else { " (no persistent root: counter not kept)" }
    );
    *CONFIG.lock() = Some(cfg);
}

/// Apply `services.disable` / `services.enable` (and safe mode) to the
/// service registry. Call just before autostart.
pub fn apply_service_overrides() {
    let cfg = get();
    let mut sd = crate::kernel::serviced::SERVICE_DAEMON.lock();
    for name in cfg.services_disable.iter() {
        match sd.disable(name) {
            Ok(()) => crate::serial_println!("[boot] service '{}' autostart disabled{}", name,
                if cfg.safe_mode { " (safe mode)" } else { "" }),
            Err(_) => crate::serial_println!("[boot] services.disable: unknown service '{}'", name),
        }
    }
    for name in cfg.services_enable.iter() {
        match sd.enable(name) {
            Ok(()) => crate::serial_println!("[boot] service '{}' autostart enabled", name),
            Err(_) => crate::serial_println!("[boot] services.enable: unknown service '{}'", name),
        }
    }
}

// ── Milestones ───────────────────────────────────────────────────────────────

/// The boot reached the point where a user can log in (the compositor has
/// registered the `display` service). Clears the failed-boot counter. Only the
/// first call per boot does anything.
pub fn milestone_reached(what: &str) {
    if MILESTONE.swap(true, Ordering::AcqRel) {
        return;
    }
    let prior = ATTEMPTS.swap(0, Ordering::Relaxed);
    crate::kernel::syscall::as_kernel(|| write_attempts(0));
    crate::serial_println!(
        "[boot] milestone '{}' reached; boot counter cleared (was {}){}",
        what, prior, if safe_mode() { " — still in SAFE MODE for this boot" } else { "" }
    );
}

/// A user asked for shutdown/reboot: the boot evidently worked, so don't count
/// it as a failure even if the desktop milestone was never reached (text mode).
pub fn note_clean_shutdown() {
    if !MILESTONE.load(Ordering::Acquire) && ATTEMPTS.load(Ordering::Relaxed) != 0 {
        ATTEMPTS.store(0, Ordering::Relaxed);
        crate::kernel::syscall::as_kernel(|| write_attempts(0));
        crate::serial_println!("[boot] clean shutdown: boot counter cleared");
    }
}

/// `SYS_BOOT_INFO` record: four little-endian u32 words —
/// [flags (bit0 safe_mode, bit1 safe_mode_auto, bit2 smp, bit3 net,
///  bit4 boot.conf applied, bit5 milestone reached), attempts, max_failures,
///  loglevel].
pub fn info_words() -> [u32; 4] {
    let c = get();
    let mut f = 0u32;
    if c.safe_mode { f |= 1; }
    if c.safe_mode_auto { f |= 2; }
    if c.smp { f |= 4; }
    if c.net { f |= 8; }
    if c.from_file { f |= 16; }
    if MILESTONE.load(Ordering::Relaxed) { f |= 32; }
    [f, ATTEMPTS.load(Ordering::Relaxed), c.max_failures, c.loglevel as u32]
}

/// Parser check used by the test-mode suite.
pub fn self_test() -> bool {
    let mut c = BootConfig::default();
    c.apply_file("# x\nloglevel = 4\nsmp=off # trailing\nservices.disable = netd, fstest\n", "test");
    c.apply_cmdline("net=0 safe_mode init=/bin/sh", "test");
    c.loglevel == 4 && !c.smp && !c.net && c.safe_mode && c.init == "/bin/sh"
        && c.services_disable.len() == 2
}
