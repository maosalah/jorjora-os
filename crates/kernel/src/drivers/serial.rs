//! مشغل المنفذ التسلسلي - Serial Port Driver
//!
//! التواصل عبر المنفذ التسلسلي للتصحيح
//! Serial port communication for debugging — plus the interactive login TTY
//! on COM1 (`ttyS0`).
//!
//! # Serial console (`-serial stdio`)
//! COM1 receive is **polled** (no IRQ 4 handler is needed): [`drive_console`]
//! runs on the syscall-return path at most once per timer tick, drains the
//! UART receive FIFO (LSR bit 0) and feeds a small line-discipline + login
//! state machine:
//!
//! * `mikro login:` / `Password:` (not echoed) — checked with
//!   `UserManager::tty_authenticate` (salted KDF, shared 3-strike lockout; it
//!   never changes the GUI session).
//! * a shell prompt. Built-ins: `help`, `cd`, `pwd`, `env`, `export K=V`,
//!   `unset K`, `logout`/`exit`/Ctrl-D. Anything else resolves through `PATH`
//!   and runs as a Ring-3 program **as the logged-in user** (their uid/gid
//!   and role capabilities, the TTY's cwd and environment); its stdout goes to
//!   the serial port and the prompt returns when it exits. Admin/Root users
//!   additionally reach the kernel-shell builtins (`service`, `ps`, `mount`…),
//!   whose output is captured and written back.
//!
//! Enabled by default; `console.serial = off` in /etc/boot.conf disables it.

#[cfg(target_arch = "x86_64")]
use uart_16550::SerialPort;
#[cfg(target_arch = "aarch64")]
use crate::arm64::uart::SerialPort;
use spin::Mutex;
use lazy_static::lazy_static;
use core::fmt;
use core::sync::atomic::{AtomicBool, AtomicU64, AtomicU8, Ordering};
use alloc::string::String;
use alloc::vec::Vec;

lazy_static! {
    /// المنفذ التسلسلي الأول
    pub static ref SERIAL1: Mutex<SerialPort> = {
        let mut serial_port = unsafe { SerialPort::new(0x3F8) };
        serial_port.init();
        Mutex::new(serial_port)
    };
}

/// تهيئة المنفذ التسلسلي
pub fn init() {
    // SERIAL1 يتم تهيئته تلقائياً عند الاستخدام الأول
}

#[doc(hidden)]
pub fn _print(args: fmt::Arguments) {
    use core::fmt::Write;
    use x86_64::instructions::interrupts;

    if crate::kernel::klog::is_panicking() {
        // Never block on SERIAL1 once panicking: its holder may be halted.
        let _ = crate::kernel::klog::RawSerial.write_fmt(args);
        return;
    }
    interrupts::without_interrupts(|| {
        SERIAL1.lock().write_fmt(args).expect("فشل في الكتابة على المنفذ التسلسلي");
    });
}

/// Print to serial port
#[macro_export]
macro_rules! serial_print {
    ($($arg:tt)*) => {
        $crate::drivers::serial::_print(format_args!($($arg)*))
    };
}

/// Print with newline, prefixed with `[<ms since boot>]` for latency profiling.
/// Every line is also recorded in the structured kernel log ring
/// (`kernel::klog`, read by `dmesg`); once the kernel is panicking it goes to
/// the UART directly instead of through the `SERIAL1` lock.
#[macro_export]
macro_rules! serial_println {
    () => ($crate::serial_print!("\n"));
    ($fmt:expr) => ($crate::kernel::klog::_println(format_args!($fmt)));
    ($fmt:expr, $($arg:tt)*) => ($crate::kernel::klog::_println(format_args!($fmt, $($arg)*)));
}

// ── Serial login console (ttyS0) ─────────────────────────────────────────────

const COM1: u16 = 0x3F8;
const LSR_DATA_READY: u8 = 0x01;
const MAX_LINE: usize = 256;

/// 0 = not yet enabled (boot in progress), 1 = on, 2 = off.
static CONSOLE_MODE: AtomicU8 = AtomicU8::new(0);
static CONSOLE_BUSY: AtomicBool = AtomicBool::new(false);
static LAST_POLL: AtomicU64 = AtomicU64::new(u64::MAX);

#[derive(Clone, Copy, PartialEq, Eq)]
enum Phase {
    Banner,
    Login,
    Password,
    Shell,
    /// A foreground program is running; input is discarded until it exits.
    Running(u64),
}

struct Tty {
    phase: Phase,
    line: String,
    last_cr: bool,
    user: String,
    uid: u32,
    gid: u32,
    privilege: crate::kernel::users::Privilege,
    cwd: String,
    env: Vec<(String, String)>,
}

static TTY: Mutex<Option<Tty>> = Mutex::new(None);

/// Enable (or not) the login console. Call once the boot configuration is
/// loaded; prompting starts on the first [`drive_console`] after boot.
pub fn console_init(enabled: bool) {
    CONSOLE_MODE.store(if enabled { 1 } else { 2 }, Ordering::Release);
    if enabled {
        crate::serial_println!("[tty] serial login console enabled on ttyS0 (COM1, polled)");
    }
}

#[cfg(target_arch = "aarch64")]
fn rx_byte() -> Option<u8> {
    crate::arm64::uart::try_get()
}

#[cfg(target_arch = "x86_64")]
fn rx_byte() -> Option<u8> {
    use x86_64::instructions::port::Port;
    unsafe {
        let mut lsr: Port<u8> = Port::new(COM1 + 5);
        if lsr.read() & LSR_DATA_READY != 0 {
            let mut data: Port<u8> = Port::new(COM1);
            Some(data.read())
        } else {
            None
        }
    }
}

/// Write console text (LF → CRLF) without interleaving with a kernel log line.
fn tty_write(s: &str) {
    use core::fmt::Write;
    x86_64::instructions::interrupts::without_interrupts(|| {
        let mut port = SERIAL1.lock();
        for b in s.bytes() {
            if b == b'\n' {
                let _ = port.write_char('\r');
            }
            port.send(b);
        }
    });
}

fn prompt(t: &Tty) {
    let sigil = if t.uid == 0 { '#' } else { '$' };
    tty_write(&alloc::format!("{}@mikro:{}{} ", t.user, t.cwd, sigil));
}

/// Poll COM1 and run the console state machine. Called from the syscall-return
/// path (no locks held, not an interrupt); one atomic load when disabled and at
/// most one pass per timer tick.
pub fn drive_console() {
    if CONSOLE_MODE.load(Ordering::Relaxed) != 1 {
        return;
    }
    let now = crate::kernel::interrupts::get_ticks();
    if LAST_POLL.swap(now, Ordering::AcqRel) == now {
        return;
    }
    if CONSOLE_BUSY.swap(true, Ordering::AcqRel) {
        return;
    }
    let mut input = [0u8; 64];
    let mut n = 0;
    while n < input.len() {
        match rx_byte() {
            Some(b) => {
                input[n] = b;
                n += 1;
            }
            None => break,
        }
    }
    // Take the state out so commands run without the TTY lock held.
    let taken = TTY.lock().take();
    let mut t = taken.unwrap_or_else(|| Tty {
        phase: Phase::Banner,
        line: String::new(),
        last_cr: false,
        user: String::new(),
        uid: u32::MAX,
        gid: u32::MAX,
        privilege: crate::kernel::users::Privilege::Guest,
        cwd: String::from("/"),
        env: Vec::new(),
    });
    if t.phase == Phase::Banner {
        tty_write("\nMikroOS serial console (ttyS0)\n\nmikro login: ");
        t.phase = Phase::Login;
    }
    if let Phase::Running(pid) = t.phase {
        if !process_alive(pid) {
            t.phase = Phase::Shell;
            prompt(&t);
        }
    }
    for &b in &input[..n] {
        feed(&mut t, b);
    }
    *TTY.lock() = Some(t);
    CONSOLE_BUSY.store(false, Ordering::Release);
}

fn process_alive(pid: u64) -> bool {
    crate::kernel::scheduler::SCHEDULER
        .lock()
        .get_process(pid)
        .map_or(false, |p| p.state != crate::kernel::scheduler::ProcessState::Terminated)
}

fn feed(t: &mut Tty, b: u8) {
    if let Phase::Running(pid) = t.phase {
        // No stdin forwarding to programs (yet); Ctrl-C interrupts the
        // foreground program (SIGINT, escalating to a kill after 5 s).
        if b == 0x03 {
            tty_write("^C\n");
            let deadline = crate::kernel::interrupts::get_ticks()
                + crate::kernel::scheduler::SIG_ESCALATE_TICKS;
            if crate::kernel::process::PROCESS_MANAGER.lock().raise_signal(pid, mikro_abi::SIGINT as u32, deadline) {
                crate::kernel::scheduler::note_sig_deadline(deadline);
            }
        }
        return;
    }
    let echo = t.phase != Phase::Password;
    match b {
        b'\r' | b'\n' => {
            if b == b'\n' && t.last_cr {
                t.last_cr = false;
                return;
            }
            t.last_cr = b == b'\r';
            tty_write("\n");
            let line = core::mem::take(&mut t.line);
            submit(t, line.trim());
        }
        0x7f | 0x08 => {
            t.last_cr = false;
            if t.line.pop().is_some() && echo {
                tty_write("\x08 \x08");
            }
        }
        0x03 => {
            // Ctrl-C: drop the line.
            t.last_cr = false;
            t.line.clear();
            tty_write("^C\n");
            match t.phase {
                Phase::Shell => prompt(t),
                _ => {
                    t.phase = Phase::Login;
                    tty_write("mikro login: ");
                }
            }
        }
        0x04 => {
            // Ctrl-D on an empty shell line: log out.
            t.last_cr = false;
            if t.phase == Phase::Shell && t.line.is_empty() {
                tty_write("logout\n");
                logout(t);
            }
        }
        0x20..=0x7e => {
            t.last_cr = false;
            if t.line.len() < MAX_LINE {
                t.line.push(b as char);
                if echo {
                    let mut buf = [0u8; 1];
                    buf[0] = b;
                    tty_write(core::str::from_utf8(&buf).unwrap_or(""));
                }
            }
        }
        _ => t.last_cr = false,
    }
}

fn logout(t: &mut Tty) {
    crate::serial_println!("[tty] ttyS0: {} logged out", t.user);
    t.phase = Phase::Login;
    t.user.clear();
    t.uid = u32::MAX;
    t.env.clear();
    tty_write("\nmikro login: ");
}

fn submit(t: &mut Tty, line: &str) {
    match t.phase {
        Phase::Login => {
            if line.is_empty() {
                tty_write("mikro login: ");
                return;
            }
            t.user = String::from(line);
            t.phase = Phase::Password;
            tty_write("Password: ");
        }
        Phase::Password => {
            let res = crate::kernel::users::USER_MANAGER.lock().tty_authenticate(&t.user, line);
            match res {
                Ok((uid, gid, privilege, home)) => {
                    t.uid = uid;
                    t.gid = gid;
                    t.privilege = privilege;
                    t.cwd = if crate::servers::filesystem::FILESYSTEM.lock().exists(&home) { home.clone() } else { String::from("/") };
                    t.env = alloc::vec![
                        (String::from("HOME"), home),
                        (String::from("PATH"), String::from("/System/bin")),
                        (String::from("USER"), t.user.clone()),
                        (String::from("LANG"), String::from("C.UTF-8")),
                        (String::from("TERM"), String::from("vt100")),
                        (String::from("SHELL"), String::from("ttyS0")),
                    ];
                    t.phase = Phase::Shell;
                    crate::serial_println!("[tty] ttyS0: login {} (uid={}, {})", t.user, uid, privilege.as_str());
                    tty_write(&alloc::format!(
                        "Welcome to MikroOS, {}. Type 'help' for console commands.\n",
                        t.user
                    ));
                    prompt(t);
                }
                Err(e) => {
                    crate::serial_println!("[tty] ttyS0: failed login for {:?}: {}", t.user, e);
                    tty_write(&alloc::format!("{}\n\nmikro login: ", e));
                    t.user.clear();
                    t.phase = Phase::Login;
                }
            }
        }
        Phase::Shell => {
            if !line.is_empty() {
                run_command(t, line);
            }
            if t.phase == Phase::Shell {
                prompt(t);
            }
        }
        Phase::Banner | Phase::Running(_) => {}
    }
}

fn env_get<'a>(t: &'a Tty, k: &str) -> Option<&'a str> {
    t.env.iter().find(|(key, _)| key == k).map(|(_, v)| v.as_str())
}

fn env_set(t: &mut Tty, k: &str, v: &str) {
    if let Some(e) = t.env.iter_mut().find(|(key, _)| key == k) {
        e.1 = String::from(v);
    } else {
        t.env.push((String::from(k), String::from(v)));
    }
}

fn abs_path(t: &Tty, p: &str) -> String {
    let joined = if p.starts_with('/') {
        String::from(p)
    } else if t.cwd == "/" {
        alloc::format!("/{}", p)
    } else {
        alloc::format!("{}/{}", t.cwd, p)
    };
    // Normalise "." and "..".
    let mut parts: Vec<&str> = Vec::new();
    for seg in joined.split('/') {
        match seg {
            "" | "." => {}
            ".." => { parts.pop(); }
            s => parts.push(s),
        }
    }
    if parts.is_empty() {
        String::from("/")
    } else {
        let mut out = String::new();
        for s in parts {
            out.push('/');
            out.push_str(s);
        }
        out
    }
}

/// Expand `$VAR` / `${VAR}` from the TTY environment.
fn expand(t: &Tty, word: &str) -> String {
    let mut out = String::new();
    let b = word.as_bytes();
    let mut i = 0;
    while i < b.len() {
        if b[i] == b'$' && i + 1 < b.len() {
            let (name, next) = if b[i + 1] == b'{' {
                match word[i + 2..].find('}') {
                    Some(end) => (&word[i + 2..i + 2 + end], i + 3 + end),
                    None => (&word[i + 1..i + 1], i + 1),
                }
            } else {
                let mut j = i + 1;
                while j < b.len() && (b[j].is_ascii_alphanumeric() || b[j] == b'_') {
                    j += 1;
                }
                (&word[i + 1..j], j)
            };
            if !name.is_empty() {
                out.push_str(env_get(t, name).unwrap_or(""));
                i = next;
                continue;
            }
        }
        out.push(b[i] as char);
        i += 1;
    }
    out
}

fn run_command(t: &mut Tty, line: &str) {
    let words: Vec<String> = line.split_whitespace().map(|w| expand(t, w)).collect();
    let Some(cmd) = words.first().cloned() else { return };
    let args: Vec<&str> = words[1..].iter().map(|s| s.as_str()).collect();
    match cmd.as_str() {
        "logout" | "exit" => {
            logout(t);
        }
        "help" => tty_write(
            "console builtins: help cd pwd env export unset whoami logout sysrq-crash\n\
             other commands run /System/bin programs (as you); admins also get the\n\
             kernel shell builtins (service, ps, mount, ...).\n",
        ),
        "pwd" => tty_write(&alloc::format!("{}\n", t.cwd)),
        // Magic-SysRq-style crash trigger for testing the crash-dump path
        // (klog::crashdump). Root only.
        "sysrq-crash" => {
            if t.privilege == crate::kernel::users::Privilege::Root {
                panic!("sysrq-crash: crash dump test requested on ttyS0 by {}", t.user);
            }
            tty_write("sysrq-crash: permission denied (root only)\n");
        }
        "whoami" => tty_write(&alloc::format!("{}\n", t.user)),
        "cd" => {
            let target = args.first().map(|a| abs_path(t, a)).unwrap_or_else(|| {
                env_get(t, "HOME").map(String::from).unwrap_or_else(|| String::from("/"))
            });
            let ok = crate::servers::filesystem::FILESYSTEM
                .lock()
                .stat(&target)
                .map_or(false, |i| i.file_type == crate::servers::filesystem::FileType::Directory);
            if ok {
                t.cwd = target;
            } else {
                tty_write(&alloc::format!("cd: {}: not a directory\n", target));
            }
        }
        // Bare `env` lists the console environment; `env [-i] K=V cmd` runs
        // /System/bin/env (which exec's `cmd` in place).
        "env" if args.is_empty() => {
            let mut s = String::new();
            for (k, v) in t.env.iter() {
                s.push_str(k);
                s.push('=');
                s.push_str(v);
                s.push('\n');
            }
            tty_write(&s);
        }
        "export" => {
            for a in args {
                match a.split_once('=') {
                    Some((k, v)) if !k.is_empty() => env_set(t, k, v),
                    _ => tty_write(&alloc::format!("export: usage: export KEY=VALUE\n")),
                }
            }
        }
        "unset" => {
            for a in args {
                t.env.retain(|(k, _)| k != a);
            }
        }
        _ => {
            if let Some(path) = find_program(t, &cmd) {
                spawn_program(t, &path, &words[1..]);
            } else if t.privilege >= crate::kernel::users::Privilege::Admin {
                crate::drivers::vga::capture_begin();
                crate::shell::commands::execute(&cmd, &args);
                let out = crate::drivers::vga::capture_take().unwrap_or_default();
                tty_write(&strip_ansi(&out));
            } else {
                tty_write(&alloc::format!("{}: command not found\n", cmd));
            }
        }
    }
}

/// Drop ANSI escape sequences (the kernel shell colours its VGA output).
fn strip_ansi(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut esc = false;
    for c in s.chars() {
        if esc {
            if c.is_ascii_alphabetic() {
                esc = false;
            }
            continue;
        }
        if c == '\x1b' {
            esc = true;
            continue;
        }
        out.push(c);
    }
    out
}

fn find_program(t: &Tty, cmd: &str) -> Option<String> {
    let fs = crate::servers::filesystem::FILESYSTEM.lock();
    let is_file = |p: &str| {
        fs.stat(p).map_or(false, |i| i.file_type == crate::servers::filesystem::FileType::Regular)
    };
    if cmd.contains('/') {
        let p = abs_path(t, cmd);
        return if is_file(&p) { Some(p) } else { None };
    }
    let path = env_get(t, "PATH").unwrap_or("/System/bin");
    for dir in path.split(':').filter(|d| d.starts_with('/')) {
        let p = alloc::format!("{}/{}", dir.trim_end_matches('/'), cmd);
        if is_file(&p) {
            return Some(p);
        }
    }
    None
}

fn spawn_program(t: &mut Tty, path: &str, args: &[String]) {
    let data = match crate::servers::filesystem::FILESYSTEM.lock().read_file(path) {
        Ok(d) => d.to_vec(),
        Err(_) => {
            tty_write(&alloc::format!("{}: cannot read\n", path));
            return;
        }
    };
    if !crate::kernel::elf::is_elf(&data) {
        tty_write(&alloc::format!("{}: not an executable\n", path));
        return;
    }
    let mut env: Vec<String> = t.env.iter().map(|(k, v)| alloc::format!("{}={}", k, v)).collect();
    env.push(alloc::format!("PWD={}", t.cwd));
    match crate::kernel::elf::create_process_env(path, &data, args.to_vec(), &env) {
        Ok(pid) => {
            // Run as the console user, not the GUI session: their uid/gid and
            // role capabilities plus the binary's per-path grant.
            let mut ctx = crate::kernel::security::SecurityContext::user(pid, t.uid, t.gid);
            ctx.privileged = t.privilege == crate::kernel::users::Privilege::Root;
            ctx.capabilities = crate::kernel::security::Capability::for_privilege(t.privilege)
                .grant(crate::kernel::security::extra_caps_for_path(path));
            crate::kernel::security::SECURITY.write().register_process(ctx);
            crate::kernel::syscall::set_process_cwd(pid, &t.cwd);
            let mut block = Vec::new();
            for e in env.iter() {
                block.extend_from_slice(e.as_bytes());
                block.push(0);
            }
            crate::kernel::syscall::env_set_block(pid, block);
            crate::kernel::usermode::request_dispatch();
            t.phase = Phase::Running(pid);
        }
        Err(e) => tty_write(&alloc::format!("{}: {}\n", path, e.as_str())),
    }
}
