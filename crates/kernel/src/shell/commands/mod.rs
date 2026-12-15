//! Shell Commands - MikroOS
//! 
//! All available shell commands for system interaction

use alloc::string::String;
use alloc::string::ToString;
use alloc::vec::Vec;
use alloc::format;

use crate::{print, println};
use crate::console::{print_success, print_error, print_warning, print_info};
use crate::drivers::vga::{VgaColor as Color, WRITER};
use crate::kernel::scheduler::{SCHEDULER, Priority};
use crate::kernel::memory::allocator::{HEAP_SIZE, HEAP_START};
use crate::shell::{SHELL, PendingPasswordAction};

mod system; mod navigation; mod files; mod attributes; mod storage;
mod environment; mod network; mod execution; mod users; mod kernel_cmds;
use system::*; use navigation::*; use files::*; use attributes::*; use storage::*;
use environment::*; use network::*; use execution::*; use users::*; use kernel_cmds::*;
// Re-export user password-flow helpers called from src/shell/mod.rs
pub(crate) use users::{do_login, do_su_with_password, do_passwd_set, do_sudo_run};

/// Available commands
const COMMANDS: &[(&str, &str)] = &[
    ("help", "Show available commands"),
    ("clear", "Clear the screen"),
    ("echo", "Print text ($VAR expansion supported)"),
    ("sysinfo", "System information"),
    ("mem", "Memory information"),
    ("ps", "List processes"),
    ("spawn", "Create new process"),
    ("kill", "Terminate process"),
    ("threads", "List threads"),
    // Navigation commands
    ("pwd", "Print working directory"),
    ("ls", "List directory contents (-a show hidden)"),
    ("cd", "Change directory (cd, cd -, cd .., cd ~)"),
    ("pushd", "Push directory onto stack and cd"),
    ("popd", "Pop directory from stack and cd"),
    ("dirs", "Show directory stack"),
    // File viewing
    ("cat", "Display file contents"),
    ("head", "Show first lines of file"),
    ("tail", "Show last lines of file"),
    ("stat", "Show file information"),
    ("tree", "Show directory tree"),
    ("ln", "Create a symbolic link (ln -s target link)"),
    ("readlink", "Print a symbolic link's target"),
    ("find", "Find files (-name/-ext/-content/-tag)"),
    ("mkdir", "Create directory"),
    ("touch", "Create empty file"),
    ("write", "Write text to file"),
    ("append", "Append text to file"),
    ("edit", "Simple text editor"),
    ("nano", "Full-screen text editor"),
    ("grep", "Search for a pattern in a file"),
    ("rm", "Remove file or directory"),
    ("rmdir", "Remove empty directory"),
    ("cp", "Copy file"),
    ("mv", "Move/rename file"),
    ("hide", "Hide a file or folder"),
    ("unhide", "Unhide a file or folder"),
    ("lock", "Lock file (prevent changes)"),
    ("unlock", "Unlock file"),
    ("tag", "Add/remove/list file tags"),
    ("attr", "Show/set file attributes"),
    ("chmod", "Change file permissions"),
    ("disks", "List block devices and partitions"),
    ("mount", "Mount a FAT volume: mount <dev> [path]"),
    ("umount", "Unmount a disk"),
    ("df", "Show disk space usage"),
    ("fsck", "Check filesystem integrity (--repair to fix)"),
    ("sync", "Flush the filesystem to persistent disk"),
    // Environment & shell
    ("env", "Show environment variables"),
    ("export", "Set environment variable"),
    ("unset", "Remove environment variable"),
    ("alias", "Show or create aliases"),
    ("unalias", "Remove an alias"),
    // Date/time
    ("date", "Show current date/time"),
    ("uptime", "Show system uptime"),
    // Network commands
    ("ifconfig", "Show/configure network interfaces"),
    ("ping", "Test network connectivity (-c count)"),
    ("netstat", "Network statistics and active connections"),
    ("route", "Show/modify routing table"),
    ("arp", "Show/modify ARP cache"),
    ("nslookup", "DNS lookup (forward and reverse)"),
    ("host", "DNS lookup (alias for nslookup)"),
    ("nc", "Netcat: open TCP/UDP connections"),
    ("wget", "HTTP GET (download URL)"),
    ("curl", "HTTP GET (alias for wget)"),
    // ELF/Execution commands
    ("exec", "Execute program (sh/mko/elf), append & to run in background"),
    ("run3", "Load ELF binary and enter Ring 3 user-mode"),
    ("readelf", "Display ELF file information"),
    ("hexdump", "Display hex dump of file"),
    ("jobs", "List background jobs"),
    ("fg", "Bring background job to foreground"),
    ("bg", "Resume stopped job in background"),
    // User management
    ("whoami", "Show current user"),
    ("login", "Log in as another user"),
    ("logout", "Log out current session"),
    ("passwd", "Change password (prompts interactively)"),
    ("useradd", "Create a new user (root)"),
    ("userdel", "Delete a user (root)"),
    ("usermod", "Modify user (--role, --lock, --unlock, --addgroup)"),
    ("users", "List all users"),
    ("groups", "List groups"),
    ("su", "Switch user (prompts for password)"),
    ("sudo", "Run command as root (checks sudoers)"),
    // Service management
    ("service", "Manage services (start/stop/restart/status/list)"),
    ("systemctl", "Alias for service"),
    // System commands
    ("ipc", "IPC channel info"),
    ("version", "Show version"),
    ("color", "Change text color"),
    ("test", "Run system tests"),
    ("about", "About MikroOS"),
    ("reboot", "Reboot system"),
    ("halt", "Halt system"),
    // Kernel modules
    ("lsmod", "List kernel modules"),
    ("modload", "Load a kernel module by name"),
    ("modunload", "Unload a kernel module by ID"),
    // SMP
    ("smpinfo", "Show CPU / SMP topology"),
    // Security & sandboxing
    ("sandbox", "Create or query sandbox for a PID"),
    ("lssec", "List active sandboxes"),
    // Filesystem quotas
    ("quota", "Show quota usage for a UID"),
    ("setquota", "Set quota limits for a UID"),
    // File locking
    ("flock", "Acquire or release an advisory file lock"),
    ("lslocks", "List all current file locks"),
    // Encryption
    ("encrypt", "Encrypt a file (AES-256-XTS)"),
    ("decrypt", "Remove encryption from a file"),
    // Mount manager
    ("mounts", "Show kernel mount table"),
    // Driver framework
    ("lsblk", "List registered block/char devices"),
];


/// Execute a command
use core::sync::atomic::{AtomicBool, Ordering};

/// When set, the GUI terminal is driving the shell: commands run synchronously
/// (output captured) and any launched program goes to the background instead of
/// foreground (the compositor can't host an interactive foreground process, and
/// dispatching one would freeze the GUI).
static GUI_MODE: AtomicBool = AtomicBool::new(false);
pub fn set_gui_mode(on: bool) {
    GUI_MODE.store(on, Ordering::Relaxed);
}

pub fn execute(command: &str, args: &[&str]) {
    let cmd = command.to_lowercase();

    if !is_builtin_exception(cmd.as_str()) && try_run_as_program(command, args) {
        return;
    }
    
    match cmd.as_str() {
        "help" | "?" => cmd_help(),
        "clear" | "cls" => cmd_clear(),
        "mem" | "memory" => cmd_memory(),
        "spawn" => cmd_spawn(args),
        "threads" | "th" => cmd_threads(),
        // Navigation
        "cd" => cmd_cd(args),
        "pushd" => cmd_pushd(args),
        "popd" => cmd_popd(),
        "dirs" => cmd_dirs(),
        // File ops that remain kernel builtins. Most file utilities (cat, ls,
        // mv, cp, rm, mkdir, rmdir, touch, stat, head, tail, chmod) are now
        // Ring-3 /bin programs, dispatched via try_run_as_program above so the
        // kernel enforces per-process permissions on them.
        "nano" | "vi" | "vim" => cmd_nano(args),
        // File attributes
        "hide" => cmd_hide(args),
        "unhide" => cmd_unhide(args),
        "lock" => cmd_lock(args),
        "unlock" => cmd_unlock(args),
        "tag" => cmd_tag(args),
        "attr" | "attrib" => cmd_attr(args),
        // Disk operations
        "disks" => cmd_disks(),
        "mount" => cmd_mount(args),
        "umount" | "unmount" => cmd_umount(args),
        "df" => cmd_df(),
        "fsck" => cmd_fsck(args),
        "sync" => cmd_sync(args),
        // Environment & shell
        "env" | "printenv" => cmd_env(),
        "export" | "set" => cmd_export(args),
        "unset" => cmd_unset(args),
        "alias" => cmd_alias(args),
        "unalias" => cmd_unalias(args),
        // Network
        "pingone" => cmd_pingone(args),
        "nc" | "netcat" => cmd_nc(args),
        "wget" | "curl" | "fetch" => cmd_wget(args),
        // ELF/Execution
        "exec" | "run" => cmd_exec(args),
        "run3" => {
            // Convenience: always switch to Ring 3 after loading ELF
            if args.is_empty() {
                println!("Usage: run3 <elf_path> [args...]");
            } else {
                let path = args[0];
                let mut augmented: Vec<String> = args.iter().map(|s| String::from(*s)).collect();
                augmented.push(String::from("--ring3"));
                let exec_args_no_path = augmented[1..].to_vec();
                execute_program_entry(path, exec_args_no_path, false);
            }
        }
        "jobs" => cmd_jobs(),
        "fg" => cmd_fg(args),
        "bg" => cmd_bg(args),
        // User management
        "login" => cmd_login(args),
        "logout" => cmd_logout(),
        "passwd" => cmd_passwd(args),
        "useradd" => cmd_useradd(args),
        "userdel" => cmd_userdel(args),
        "usermod" => cmd_usermod(args),
        "users" | "w" => cmd_users(),
        "groups" => cmd_groups(args),
        "su" => cmd_su(args),
        "sudo" => cmd_sudo(args),
        // Service management
        "service" | "systemctl" => crate::shell::service_commands::cmd_service(args),
        // System
        "ipc" => cmd_ipc(),
        "color" => cmd_color(args),
        "test" => cmd_test(),
        "reboot" | "restart" => cmd_reboot(),
        "halt" | "shutdown" | "exit" => cmd_halt(),
        // Kernel modules
        "lsmod" => cmd_lsmod(),
        "modload" => cmd_modload(args),
        "modunload" => cmd_modunload(args),
        // SMP
        "smpinfo" => cmd_smpinfo(),
        // Sandboxing
        "sandbox" => cmd_sandbox(args),
        "lssec" => cmd_lssec(),
        // Quotas
        "quota" => cmd_quota(args),
        "setquota" => cmd_setquota(args),
        // File locking
        "flock" => cmd_flock(args),
        "lslocks" => cmd_lslocks(),
        // Encryption
        "encrypt" => cmd_encrypt(args),
        "decrypt" => cmd_decrypt(args),
        // Mount manager
        "mounts" => cmd_mounts(),
        // Driver framework
        "lsblk" => cmd_lsblk(),
        
        _ => {
            if try_run_as_program(command, args) {
                return;
            }
            print_error(&format!("Unknown command: {}", command));
            println!("Type 'help' for available commands");
        }
    }
}

pub(super) fn is_builtin_exception(cmd: &str) -> bool {
    matches!(
        cmd,
        "help" | "?" |
        "clear" | "cls" |
        "cd" | "pushd" | "popd" | "dirs" |
        "export" | "set" | "unset" | "alias" | "unalias" |
        "login" | "logout" | "passwd" | "su" | "sudo" |
        "exec" | "run" | "run3" |
        "jobs" | "fg" | "bg" |
        "service" | "systemctl" |
        "reboot" | "restart" | "halt" | "shutdown" | "exit"
    )
}

/// Autocomplete
pub fn autocomplete(partial: &str) -> Option<String> {
    let partial = partial.to_lowercase();
    
    for (cmd, _) in COMMANDS {
        if cmd.starts_with(&partial) {
            return Some(String::from(*cmd));
        }
    }
    
    None
}

// ── Permission helpers ─────────────────────────────────────────────────────

/// Returns true if the effective session is root (uid=0 or sudo-elevated).
/// Prints a "permission denied" error if not.
pub(super) fn require_root() -> bool {
    use crate::kernel::users::USER_MANAGER;
    let mgr = USER_MANAGER.lock();
    if mgr.is_root() {
        return true;
    }
    let name = mgr.current_session()
        .map(|s| s.username.as_str())
        .unwrap_or("unknown")
        .to_string();
    drop(mgr);
    print_error(&alloc::format!(
        "Permission denied. Try: sudo <command>  (user '{}' not root)", name
    ));
    false
}

/// Returns true if the session has Admin or higher privilege (or is root via sudo).
#[allow(dead_code)]
pub(super) fn require_admin() -> bool {
    use crate::kernel::users::{USER_MANAGER, Privilege};
    let mgr = USER_MANAGER.lock();
    let ok = mgr.current_session()
        .map(|s| s.privilege >= Privilege::Admin || s.euid == 0)
        .unwrap_or(false);
    if ok { return true; }
    drop(mgr);
    print_error("Permission denied. Admin or root required.");
    false
}

// ── Command Implementations ─────────────────────────────────────────────────

/// Normalize a path - resolve .., ., and make it absolute
pub(super) fn normalize_path(path: &str) -> String {
    use crate::shell::SHELL;
    
    // Handle special cases
    if path.is_empty() || path == "~" {
        return String::from("/");
    }
    
    // Make path absolute if relative
    let absolute_path = if path.starts_with('/') {
        String::from(path)
    } else if path.starts_with("~/") {
        // ~/something -> /something
        format!("/{}", &path[2..])
    } else {
        // Relative path
        let shell = SHELL.lock();
        let cwd = &shell.current_dir;
        if cwd == "/" {
            format!("/{}", path)
        } else {
            format!("{}/{}", cwd, path)
        }
    };
    
    // Split into components and process
    let mut components: Vec<&str> = Vec::new();
    
    for part in absolute_path.split('/') {
        match part {
            "" | "." => {
                // Empty or current dir - skip
            }
            ".." => {
                // Parent dir - pop if possible
                components.pop();
            }
            _ => {
                components.push(part);
            }
        }
    }
    
    // Reconstruct path
    if components.is_empty() {
        String::from("/")
    } else {
        format!("/{}", components.join("/"))
    }
}

/// Resolve path relative to current directory (with normalization)
pub(super) fn resolve_path(path: &str) -> String {
    normalize_path(path)
}

/// Synthetic / kernel-managed trees that are rebuilt every boot and are never
/// persisted to disk (device nodes, process/system info, and the program store).
pub(super) fn is_synthetic_path(path: &str) -> bool {
    // /tmp is RAM-only (C-14): never persisted, purged from disk at boot.
    matches!(path, "/dev" | "/proc" | "/sys" | "/System/bin" | "/tmp")
        || path.starts_with("/tmp/")
        || path.starts_with("/dev/")
        || path.starts_with("/proc/")
        || path.starts_with("/sys/")
        || path.starts_with("/System/bin/")
}

/// Every real path under `/` is disk-backed; the VFS is a write-through cache.
pub(super) fn is_persistent_path(path: &str) -> bool {
    path.len() > 1 && path.starts_with('/') && !is_synthetic_path(path)
}

/// Map a VFS path to its on-disk MikroFS name (stored without the leading `/`).
pub(super) fn get_disk_name(path: &str) -> Option<String> {
    if is_persistent_path(path) {
        Some(path[1..].to_string())
    } else {
        None
    }
}

pub(super) fn attrs_from_file_info(info: &crate::servers::filesystem::FileInfo) -> crate::servers::mikrofs::FileAttributes {
    info.to_disk_attrs()
}

/// Write a redirected builtin's output to `path` (`>` truncates, `>>` appends),
/// creating the file if needed and persisting it like other shell file writes.
pub(super) fn write_redirect(path: &str, append: bool, data: &[u8]) -> Result<(), &'static str> {
    use crate::servers::filesystem::{FileType, FILESYSTEM};

    let path = resolve_path(path);
    {
        let mut fs = FILESYSTEM.lock();
        if !fs.exists(&path) {
            let (parent, name) = match path.rfind('/') {
                Some(0) => ("/", &path[1..]),
                Some(i) => (&path[..i], &path[i + 1..]),
                None => return Err("invalid path"),
            };
            if name.is_empty() {
                return Err("invalid path");
            }
            fs.create_file(parent, name).map_err(|_| "cannot create file")?;
        }
        match fs.stat(&path) {
            Ok(info) if info.file_type == FileType::Regular => {}
            Ok(_) => return Err("not a regular file"),
            Err(_) => return Err("cannot open file"),
        }
        let mut content = if append {
            fs.read_file(&path).map(|d| d.to_vec()).unwrap_or_default()
        } else {
            Vec::new()
        };
        content.extend_from_slice(data);
        fs.write_file(&path, &content).map_err(|_| "write failed")?;
    }
    sync_to_disk(&path);
    Ok(())
}

/// Sync a file to persistent disk storage (if under /hd)
pub(super) fn sync_to_disk(path: &str) {
    use crate::servers::{
        filesystem::{FileType, FILESYSTEM},
        mikrofs,
    };
    
    if !is_persistent_path(path) {
        return;
    }
    
    if let Some(disk_name) = get_disk_name(path) {
        let file_type = {
            let fs = FILESYSTEM.lock();
            match fs.stat(path) {
                Ok(info) => info.file_type,
                Err(_) => return,
            }
        };

        if file_type == FileType::Directory || file_type == FileType::MountPoint {
            sync_dir_to_disk(path);
            return;
        }

        // Get content and attributes from VFS
        let (content, attrs) = {
            let fs = FILESYSTEM.lock();
            let content = match fs.read_file(path) {
                Ok(data) => data.to_vec(),
                Err(_) => return,
            };
            let attrs = match fs.stat(path) {
                Ok(info) => info.to_disk_attrs(),
                Err(_) => mikrofs::FileAttributes::default(),
            };
            (content, attrs)
        };

        sync_parent_dirs_to_disk(path);
        
        // Create file in mikrofs if it doesn't exist
        if !mikrofs::exists(&disk_name) {
            if mikrofs::create_file(&disk_name).is_err() {
                return;
            }
        } else if mikrofs::is_dir(&disk_name).unwrap_or(false) {
            if mikrofs::delete_file(&disk_name).is_err() || mikrofs::create_file(&disk_name).is_err() {
                return;
            }
        }
        
        // Write content and attributes to persistent storage
        let _ = mikrofs::write_file(&disk_name, &content);
        let _ = mikrofs::set_attributes(&disk_name, &attrs);
    }
}

/// Sync a directory entry to persistent disk storage.
pub(super) fn sync_dir_to_disk(path: &str) {
    use crate::servers::{
        filesystem::{FileType, FILESYSTEM},
        mikrofs,
    };

    if !is_persistent_path(path) {
        return;
    }

    if let Some(disk_name) = get_disk_name(path) {
        let attrs = {
            let fs = FILESYSTEM.lock();
            let info = match fs.stat(path) {
                Ok(info) => info,
                Err(_) => return,
            };
            if info.file_type != FileType::Directory && info.file_type != FileType::MountPoint {
                return;
            }
            attrs_from_file_info(&info)
        };

        if !mikrofs::exists(&disk_name) {
            if mikrofs::create_dir(&disk_name).is_err() {
                return;
            }
        } else if !mikrofs::is_dir(&disk_name).unwrap_or(false) {
            if mikrofs::delete_file(&disk_name).is_err() || mikrofs::create_dir(&disk_name).is_err() {
                return;
            }
        }
        let _ = mikrofs::set_attributes(&disk_name, &attrs);
    }
}

pub(super) fn sync_parent_dirs_to_disk(path: &str) {
    let Some(disk_name) = get_disk_name(path) else {
        return;
    };
    let parts: Vec<&str> = disk_name.split('/').filter(|p| !p.is_empty()).collect();
    let mut current = String::new();
    for part in parts.iter().take(parts.len().saturating_sub(1)) {
        current.push('/');
        current.push_str(part);
        sync_dir_to_disk(&current);
    }
}



pub(super) fn sync_tree_to_disk(path: &str) -> usize {
    use crate::servers::filesystem::{FileType, FILESYSTEM};

    if !is_persistent_path(path) {
        return 0;
    }

    let info = {
        let fs = FILESYSTEM.lock();
        match fs.stat(path) {
            Ok(info) => info,
            Err(_) => return 0,
        }
    };

    match info.file_type {
        FileType::Regular => {
            sync_to_disk(path);
            1
        }
        FileType::Directory | FileType::MountPoint => {
            sync_parent_dirs_to_disk(path);
            sync_dir_to_disk(path);
            let children: Vec<String> = {
                let fs = FILESYSTEM.lock();
                match fs.read_dir(path) {
                    Ok(entries) => entries
                        .iter()
                        .map(|entry| {
                            if path == "/" {
                                format!("/{}", entry.name)
                            } else {
                                format!("{}/{}", path, entry.name)
                            }
                        })
                        .collect(),
                    Err(_) => return 0,
                }
            };
            let mut synced = if path == "/" { 0 } else { 1 };
            for child in children {
                synced += sync_tree_to_disk(&child);
            }
            synced
        }
        _ => 0,
    }
}

pub(super) fn execute_program_entry(path: &str, exec_args: Vec<String>, background: bool) {
    use crate::kernel::executor::{check_exec_permission, execute_program, ExecResult, detect_program_type, ProgramType};
    use crate::kernel::elf::is_elf;

    // Resolve path — check cwd then /bin
    let full_path = {
        let resolved = resolve_path(path);
        let fs = crate::servers::filesystem::FILESYSTEM.lock();
        if fs.read_file(&resolved).is_ok() {
            resolved
        } else if !path.starts_with('/') {
            let bin_path = alloc::format!("/System/bin/{}", path);
            if fs.read_file(&bin_path).is_ok() {
                bin_path
            } else {
                resolved
            }
        } else {
            resolved
        }
    };

    if let Err(e) = check_exec_permission(&full_path) {
        print_error(&e.message());
        return;
    }

    // Read file data
    let data = {
        let fs = crate::servers::filesystem::FILESYSTEM.lock();
        match fs.read_file(&full_path) {
            Ok(d) => d.to_vec(),
            Err(e) => {
                print_error(&alloc::format!("Cannot read '{}': {:?}", path, e));
                return;
            }
        }
    };

    let prog_type = detect_program_type(&full_path, &data);

    // ── ELF path (auto-detected or unknown extension) ─────────────────────────
    if prog_type == ProgramType::Unknown || is_elf(&data) {
        if !is_elf(&data) {
            print_error("Unknown executable format");
            return;
        }
        let run_ring3 = exec_args.iter().any(|a| a == "--ring3");
        let filtered: Vec<String> = exec_args.iter().filter(|a| a.as_str() != "--ring3").cloned().collect();

        match crate::kernel::elf::create_process(&full_path, &data, filtered) {
            Ok(pid) => {
                let cwd = crate::shell::SHELL.lock().current_dir.clone();
                crate::kernel::syscall::set_process_cwd(pid, &cwd);
                if background {
                    let job_id = crate::kernel::serviced::JOB_TABLE.lock()
                        .add(pid, &full_path);
                    print_success(&alloc::format!(
                        "[{}] {} running in background (pid={})", job_id, full_path, pid
                    ));
                } else {
                    crate::shell::mark_foreground_process(pid);
                    print_success(&alloc::format!("ELF process created: PID {}", pid));
                    print_info("registered with scheduler, dispatching to Ring 3");
                }
                crate::kernel::usermode::request_dispatch();
                if run_ring3 {
                    print_info("Process queued — dispatching to Ring 3");
                }
            }
            Err(e) => print_error(&alloc::format!("Failed to load ELF: {}", e.as_str())),
        }
        return;
    }

    // ── Script / bytecode path ────────────────────────────────────────────────
    // Register a scheduler process so this program appears in `ps`.
    let proc_name = full_path.split('/').last().unwrap_or(full_path.as_str()).to_string();
    let sched_pid = crate::kernel::scheduler::spawn(&proc_name, crate::kernel::scheduler::Priority::Normal);

    match prog_type {
        ProgramType::ShellScript => print_info(&alloc::format!("Running script: {} (pid={})", full_path, sched_pid)),
        ProgramType::Bytecode    => print_info(&alloc::format!("Running MKO: {} (pid={})", full_path, sched_pid)),
        ProgramType::Elf         => print_info(&alloc::format!("Running ELF: {} (pid={})", full_path, sched_pid)),
        _ => {}
    }

    if background {
        // Register in the job table so `jobs` shows this entry.
        let job_id = crate::kernel::serviced::JOB_TABLE.lock().add(sched_pid, &full_path);
        print_success(&alloc::format!("[{}] {} & (pid={})", job_id, full_path, sched_pid));
    }

    match execute_program(&full_path, &exec_args) {
        ExecResult::Success(code) => { if code != 0 { println!("Exit code: {}", code); } }
        ExecResult::Output(output) => { print!("{}", output); }
        ExecResult::Error(msg)   => print_error(&msg),
        ExecResult::Process(pid) => println!("[{}] spawned", pid),
    }

    // Mark job done and remove the transient process entry from the scheduler.
    if background {
        crate::kernel::serviced::JOB_TABLE.lock().on_process_exit(sched_pid);
    }
    crate::kernel::scheduler::terminate_process(sched_pid);
}

pub(super) fn try_run_as_program(command: &str, args: &[&str]) -> bool {
    use crate::servers::filesystem::FILESYSTEM;

    // Strip trailing & from args to detect background flag
    let background = args.last().map(|&a| a == "&").unwrap_or(false);
    let clean_args: &[&str] = if background { &args[..args.len()-1] } else { args };

    let direct = resolve_path(command);
    let mut candidate: Option<String> = None;

    {
        let fs = FILESYSTEM.lock();
        if fs.read_file(&direct).is_ok() {
            candidate = Some(direct.clone());
        } else if !command.starts_with('/') {
            let bin_path = alloc::format!("/System/bin/{}", command);
            if fs.read_file(&bin_path).is_ok() {
                candidate = Some(bin_path);
            }
        }
    }

    // Also try with common ELF extensions if the bare name wasn't found.
    if candidate.is_none() && !command.starts_with('/') {
        let fs = FILESYSTEM.lock();
        for ext in &["", ".elf", ".mko", ".sh"] {
            let p = alloc::format!("/System/bin/{}{}", command, ext);
            if fs.read_file(&p).is_ok() {
                candidate = Some(p);
                break;
            }
        }
    }

    if let Some(path) = candidate {
        let exec_args: Vec<String> = clean_args.iter().map(|s| String::from(*s)).collect();
        execute_program_entry(&path, exec_args, background);
        true
    } else {
        false
    }
}

