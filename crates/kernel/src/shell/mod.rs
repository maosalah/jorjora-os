//! Shell - MikroOS Command Line Interface
//! 
//! Simple command line shell for system interaction

pub mod commands;
pub mod service_commands;

use alloc::string::String;
use alloc::vec::Vec;
use alloc::collections::BTreeMap;
use alloc::format;
use spin::Mutex;
use lazy_static::lazy_static;
use pc_keyboard::KeyCode;

use crate::{print, println};
use core::sync::atomic::{AtomicBool, Ordering};

/// Set while a shell command runs synchronously in kernel context. While set,
/// the timer IRQ only advances the clock (no scheduling) and the keyboard IRQ
/// routes Ctrl+C to `INTERRUPT_PENDING` instead of re-entering the line editor,
/// so a long-running builtin can be interrupted instead of hanging the system.
static COMMAND_ACTIVE: AtomicBool = AtomicBool::new(false);
static INTERRUPT_PENDING: AtomicBool = AtomicBool::new(false);

/// True while a shell command is executing in kernel context.
pub fn command_active() -> bool {
    COMMAND_ACTIVE.load(Ordering::SeqCst)
}

/// Set the "command active" guard and return its previous value. Used by
/// blocking kernel work (e.g. a ping syscall from a Ring-3 program) that must
/// enable interrupts so the PIT keeps ticking, while preventing the timer IRQ
/// from scheduling away and abandoning the in-progress kernel stack.
pub fn set_command_active(active: bool) -> bool {
    COMMAND_ACTIVE.swap(active, Ordering::SeqCst)
}

/// True if the user pressed Ctrl+C since the current command started.
pub fn interrupt_requested() -> bool {
    INTERRUPT_PENDING.load(Ordering::SeqCst)
}

/// Called from the keyboard IRQ when Ctrl+C arrives during a running command.
pub fn request_interrupt() {
    INTERRUPT_PENDING.store(true, Ordering::SeqCst);
}

fn clear_interrupt() {
    INTERRUPT_PENDING.store(false, Ordering::SeqCst);
}

/// Command buffer size
const COMMAND_BUFFER_SIZE: usize = 256;
/// History size
const HISTORY_SIZE: usize = 50;
/// Directory stack size
#[allow(dead_code)]
const DIR_STACK_SIZE: usize = 20;
/// Max environment variables
#[allow(dead_code)]
const MAX_ENV_VARS: usize = 64;
/// Max aliases
#[allow(dead_code)]
const MAX_ALIASES: usize = 32;

/// Pending action to complete after password is entered
#[derive(Clone)]
pub enum PendingPasswordAction {
    /// No pending action
    None,
    /// Log in as this username
    Login(String),
    /// Switch user to this username
    Su(String),
    /// Run these command-args elevated via sudo
    Sudo(Vec<String>),
    /// Set new password for this username
    PasswdNew(String),
}

/// Shell state
pub struct ShellState {
    /// Current line
    current_line: String,
    /// Cursor position
    cursor_pos: usize,
    /// Command history
    history: Vec<String>,
    /// History position
    history_pos: usize,
    /// Current directory
    pub current_dir: String,
    /// Previous directory (for cd -)
    pub previous_dir: String,
    /// Directory stack (for pushd/popd)
    pub dir_stack: Vec<String>,
    /// Environment variables
    pub env_vars: BTreeMap<String, String>,
    /// Command aliases
    pub aliases: BTreeMap<String, String>,
    /// Is shell running
    running: bool,
    /// Are we collecting a password (no echo)
    pub password_mode: bool,
    /// Buffer for hidden password input
    pub password_buf: String,
    /// What to do with the password once entered
    pub pending_action: PendingPasswordAction,
    /// In-kernel clipboard (copy/paste buffer)
    pub clipboard: String,
    /// Selection start index in current_line (None = no selection)
    pub select_start: Option<usize>,
    /// Selection end index in current_line (exclusive)
    pub select_end: Option<usize>,
    /// Foreground Ring-3 process currently owning the terminal.
    pub foreground_pid: Option<u64>,
    /// Console login gate: while true, the shell shows a login screen and runs
    /// no commands until a user authenticates.
    pub login_required: bool,
    /// Login screen phase: false = entering username, true = entering password.
    pub login_pw_phase: bool,
    /// Username captured during the login screen's first phase.
    pub login_username: String,
    /// First-boot setup for an account with no password: `None` = normal
    /// login, `Some("")` = entering the new password, `Some(pw)` = confirming.
    pub login_new_pw: Option<String>,
}

impl ShellState {
    /// Create new shell state
    pub const fn new() -> Self {
        ShellState {
            current_line: String::new(),
            cursor_pos: 0,
            history: Vec::new(),
            history_pos: 0,
            current_dir: String::new(),
            previous_dir: String::new(),
            dir_stack: Vec::new(),
            env_vars: BTreeMap::new(),
            aliases: BTreeMap::new(),
            running: false,
            password_mode: false,
            password_buf: String::new(),
            pending_action: PendingPasswordAction::None,
            clipboard: String::new(),
            select_start: None,
            select_end: None,
            foreground_pid: None,
            login_required: false,
            login_pw_phase: false,
            login_username: String::new(),
            login_new_pw: None,
        }
    }

    /// Initialize shell
    pub fn init(&mut self) {
        self.current_dir = String::from("/root");
        self.previous_dir = String::from("/root");
        self.running = true;

        // Set default environment variables
        self.env_vars.insert(String::from("HOME"), String::from("/root"));
        self.env_vars.insert(String::from("USER"), String::from("root"));
        self.env_vars.insert(String::from("SHELL"), String::from("/System/bin/msh"));
        self.env_vars.insert(String::from("PATH"), String::from("/System/bin:/usr/bin"));
        self.env_vars.insert(String::from("PS1"), String::from("mikro:$PWD $ "));
        
        // Set default aliases
        self.aliases.insert(String::from("ll"), String::from("ls -l"));
        self.aliases.insert(String::from("la"), String::from("ls -a"));
        self.aliases.insert(String::from(".."), String::from("cd .."));
        self.aliases.insert(String::from("cls"), String::from("clear"));
    }
}

lazy_static! {
    /// Global shell state
    pub static ref SHELL: Mutex<ShellState> = Mutex::new(ShellState::new());
}

/// Start the shell
pub fn start() {
    SHELL.lock().init();
    crate::drivers::vga::show_cursor();

    // Require console authentication before any command can run. We do NOT clear
    // the bootstrap session here — the kernel still needs it to launch the init
    // process right after this returns — but the `login_required` gate blocks
    // every interactive command until `finish_login` succeeds, at which point the
    // session is replaced with the authenticated user's. No command can run as
    // the bootstrap root identity without logging in.
    {
        let mut shell = SHELL.lock();
        shell.login_required = true;
        shell.login_pw_phase = false;
        shell.login_username.clear();
        shell.login_new_pw = None;
    }
    prompt_login_user();
}

/// Print the login banner and the "login:" username prompt.
fn prompt_login_user() {
    println!();
    println!("\x1b[1;36m  MikroOS\x1b[0m - secure console login");
    println!("  (fresh system: log in as \x1b[1mroot\x1b[0m to create its password)");
    print!("\x1b[1;32mlogin:\x1b[0m ");
}

/// Attempt to authenticate; on success drop the login gate and start the shell
/// session, on failure return to the username prompt.
fn finish_login(username: &str, password: &str) {
    use crate::kernel::users::USER_MANAGER;
    // First-boot setup (same rule as the greeter's EAGAIN flow): an account
    // with no password never logs in blank; the password typed here is created
    // (entered twice, `MIN_PASSWORD_LEN` minimum), persisted, then used.
    let setup = SHELL.lock().login_new_pw.take();
    if let Some(first) = setup {
        if first.is_empty() {
            if password.chars().count() < crate::kernel::users::MIN_PASSWORD_LEN {
                println!();
                println!(
                    "\x1b[1;31mPassword too short\x1b[0m (at least {} characters).",
                    crate::kernel::users::MIN_PASSWORD_LEN
                );
                SHELL.lock().login_new_pw = Some(String::new());
                print!("\x1b[1;32mnew password:\x1b[0m ");
                return;
            }
            SHELL.lock().login_new_pw = Some(String::from(password));
            print!("\r\n\x1b[1;32mconfirm password:\x1b[0m ");
            return;
        }
        let res = if first == password {
            USER_MANAGER.lock().set_initial_password(username, password)
        } else {
            Err("passwords do not match")
        };
        match res {
            Ok(()) => {
                crate::kernel::users::save_to_disk();
                crate::serial_println!("[auth] console: initial password set for {:?}", username);
            }
            Err(e) => {
                println!();
                println!("\x1b[1;31mPassword not set:\x1b[0m {}", e);
                let mut shell = SHELL.lock();
                shell.login_pw_phase = false;
                shell.login_username.clear();
                drop(shell);
                prompt_login_user();
                return;
            }
        }
    }
    let outcome = {
        let mut mgr = USER_MANAGER.lock();
        mgr.login(username, password)
    };
    match outcome {
        Ok(uid) => {
            // Establish the shell session: home dir + USER env.
            let home = {
                let mgr = USER_MANAGER.lock();
                mgr.current_session().map(|s| s.cwd.clone()).unwrap_or_else(|| String::from("/"))
            };
            {
                let mut shell = SHELL.lock();
                shell.login_required = false;
                shell.login_pw_phase = false;
                shell.login_username.clear();
                shell.current_dir = home.clone();
                shell.env_vars.insert(String::from("USER"), String::from(username));
                shell.env_vars.insert(String::from("HOME"), home);
            }
            println!();
            println!("\x1b[1;32mWelcome, {}\x1b[0m (uid={}). Type `help` to get started.", username, uid);
            print_prompt();
        }
        Err(e) => {
            println!();
            println!("\x1b[1;31mLogin incorrect:\x1b[0m {}", e);
            let mut shell = SHELL.lock();
            shell.login_pw_phase = false;
            shell.login_username.clear();
            drop(shell);
            prompt_login_user();
        }
    }
}

/// Print prompt (Linux-style: user@host:dir #/$)
fn print_prompt() {
    let _ = print_prompt_colored(true);
}

fn prompt_context() -> (String, String, bool, usize) {
    let (dir, username, is_root) = {
        let shell = SHELL.lock();
        let dir = shell.current_dir.clone();
        drop(shell);
        let mgr = crate::kernel::users::USER_MANAGER.lock();
        let (username, is_root) = match mgr.current_session() {
            Some(s) => (s.username.clone(), s.is_root()),
            None    => (String::from("nobody"), false),
        };
        (dir, username, is_root)
    };
    let visible_len = username.len() + "@mikro:".len() + dir.len() + 3;
    (dir, username, is_root, visible_len)
}

fn print_prompt_colored(leading_newline: bool) -> usize {
    let (dir, username, is_root, visible_len) = prompt_context();
    let marker = if is_root { '#' } else { '$' };
    let marker_color = if is_root { "1;31" } else { "1;32" };
    if leading_newline {
        print!("\n");
    }
    print!(
        "\x1b[1;32m{}\x1b[0m@\x1b[1;36mmikro\x1b[0m:\x1b[1;34m{}\x1b[0m \x1b[{}m{}\x1b[0m ",
        username,
        dir,
        marker_color,
        marker
    );
    visible_len
}

pub fn mark_foreground_process(pid: u64) {
    let mut shell = SHELL.lock();
    shell.foreground_pid = Some(pid);
}

/// Returns the Ring-3 process currently owning the terminal, if any.
pub fn foreground_pid() -> Option<u64> {
    SHELL.lock().foreground_pid
}

pub fn on_foreground_process_exit(pid: u64, _status: i32) {
    let should_prompt = {
        let mut shell = SHELL.lock();
        if shell.foreground_pid == Some(pid) {
            shell.foreground_pid = None;
            shell.current_line.clear();
            shell.cursor_pos = 0;
            shell.select_start = None;
            shell.select_end = None;
            crate::drivers::keyboard::stdin_clear();
            true
        } else {
            false
        }
    };

    if should_prompt {
        print_prompt();
    }
}

fn selected_range(shell: &ShellState) -> Option<(usize, usize)> {
    let (Some(start), Some(end)) = (shell.select_start, shell.select_end) else {
        return None;
    };
    let len = shell.current_line.len();
    let lo = core::cmp::min(start, end).min(len);
    let hi = core::cmp::max(start, end).min(len);
    if lo < hi {
        Some((lo, hi))
    } else {
        None
    }
}

/// Handle key press
pub fn handle_key(c: char) {
    let mut shell = SHELL.lock();

    // ── Password input mode ──────────────────────────────────────────────────
    // Checked before the login gate: `password_mode` is only ever set by a
    // command that already ran past login (`passwd`/`su`/…), so on the console
    // it implies `!login_required`. A GUI terminal runs commands directly (it is
    // not subject to the console login gate), so its `passwd` sub-flow must be
    // masked here rather than falling through to the login username echo.
    if shell.password_mode {
        match c {
            '\n' | '\r' => {
                let pwd    = shell.password_buf.clone();
                let action = shell.pending_action.clone();
                shell.password_mode = false;
                shell.password_buf.clear();
                shell.pending_action = PendingPasswordAction::None;
                drop(shell);
                println!(); // newline after hidden input
                process_password_action(action, &pwd);
                print_prompt();
            }
            '\x08' | '\x7f' => {
                // Backspace — erase one * from screen
                if !shell.password_buf.is_empty() {
                    shell.password_buf.pop();
                    drop(shell);
                    print!("\x08 \x08"); // erase the * character
                }
            }
            '\x03' => {
                // Ctrl+C — abort password input
                shell.password_mode = false;
                shell.password_buf.clear();
                shell.pending_action = PendingPasswordAction::None;
                drop(shell);
                println!("^C");
                print_prompt();
            }
            c if c.is_ascii_graphic() || c == ' ' => {
                shell.password_buf.push(c);
                drop(shell);
                print!("*"); // mask each character
            }
            _ => {}
        }
        return;
    }

    // ── Console login screen ─────────────────────────────────────────────────
    // Gates the shell until a user authenticates. Username phase echoes; the
    // password phase is masked. No history/editing beyond backspace here.
    if shell.login_required {
        match c {
            '\n' | '\r' => {
                if !shell.login_pw_phase {
                    // Username entered → move to (masked) password phase.
                    let user = String::from(shell.current_line.trim());
                    shell.current_line.clear();
                    shell.cursor_pos = 0;
                    if user.is_empty() {
                        drop(shell);
                        prompt_login_user();
                        return;
                    }
                    shell.login_username = user.clone();
                    shell.login_pw_phase = true;
                    shell.password_buf.clear();
                    drop(shell);
                    let setup = crate::kernel::users::USER_MANAGER.lock().needs_password_setup(&user);
                    if setup {
                        SHELL.lock().login_new_pw = Some(String::new());
                        print!("\r\n{} has no password yet. Create one.", user);
                        print!("\r\n\x1b[1;32mnew password:\x1b[0m ");
                    } else {
                        print!("\r\n\x1b[1;32mpassword:\x1b[0m ");
                    }
                } else {
                    // Password entered → authenticate.
                    let user = shell.login_username.clone();
                    let pass = shell.password_buf.clone();
                    shell.password_buf.clear();
                    drop(shell);
                    finish_login(&user, &pass);
                }
            }
            '\x08' | '\x7f' => {
                if !shell.login_pw_phase {
                    if shell.cursor_pos > 0 {
                        let p = shell.cursor_pos - 1;
                        shell.current_line.remove(p);
                        shell.cursor_pos = p;
                        drop(shell);
                        print!("\x08 \x08");
                    }
                } else if !shell.password_buf.is_empty() {
                    shell.password_buf.pop();
                    drop(shell);
                    print!("\x08 \x08");
                }
            }
            '\x03' => {
                // Ctrl+C — restart the login from the username prompt.
                shell.login_pw_phase = false;
                shell.login_username.clear();
                shell.login_new_pw = None;
                shell.password_buf.clear();
                shell.current_line.clear();
                shell.cursor_pos = 0;
                drop(shell);
                prompt_login_user();
            }
            c if c.is_ascii_graphic() || c == ' ' => {
                if !shell.login_pw_phase {
                    let pos = shell.cursor_pos;
                    shell.current_line.insert(pos, c);
                    shell.cursor_pos = pos + 1;
                    drop(shell);
                    print!("{}", c);
                } else {
                    shell.password_buf.push(c);
                    drop(shell);
                    print!("*");
                }
            }
            _ => {}
        }
        return;
    }

    // ── Normal input mode ─────────────────────────────────────────────────────
    match c {
        // Enter - execute command
        '\n' | '\r' => {
            let cmd = shell.current_line.clone();
            
            // Add to history
            if !cmd.is_empty() {
                if shell.history.len() >= HISTORY_SIZE {
                    shell.history.remove(0);
                }
                shell.history.push(cmd.clone());
                shell.history_pos = shell.history.len();
            }
            
            shell.current_line.clear();
            shell.cursor_pos = 0;
            drop(shell);
            
            println!();
            // Run the command with interrupts enabled and a re-entrancy guard so
            // the PIT keeps advancing (tick-based timeouts work) and Ctrl+C can be
            // captured — without the timer abandoning this kernel stack via the
            // scheduler. See COMMAND_ACTIVE.
            clear_interrupt();
            COMMAND_ACTIVE.store(true, Ordering::SeqCst);
            x86_64::instructions::interrupts::enable();
            execute_command(&cmd);
            x86_64::instructions::interrupts::disable();
            COMMAND_ACTIVE.store(false, Ordering::SeqCst);
            clear_interrupt();
            // Only reprint prompt if not now in password mode
            let should_prompt = {
                let shell = SHELL.lock();
                !shell.password_mode && shell.foreground_pid.is_none()
            };
            if should_prompt {
                print_prompt();
            }
        }
        
        // Backspace
        '\x08' | '\x7f' => {
            if let Some((lo, hi)) = selected_range(&shell) {
                shell.current_line.drain(lo..hi);
                shell.cursor_pos = lo;
                shell.select_start = None;
                shell.select_end = None;
                drop(shell);
                redraw_line();
            } else {
                let pos = shell.cursor_pos;
                if pos > 0 {
                    let new_pos = pos - 1;
                    shell.cursor_pos = new_pos;
                    shell.current_line.remove(new_pos);
                    drop(shell);
                    redraw_line();
                }
            }
        }
        
        // Tab - autocomplete
        '\t' => {
            let partial = shell.current_line.clone();
            drop(shell);
            if let Some(completion) = commands::autocomplete(&partial) {
                let mut shell = SHELL.lock();
                shell.current_line = completion;
                shell.cursor_pos = shell.current_line.len();
                drop(shell);
                redraw_line();
            }
        }
        
        // Ctrl+C — copy selection if any, otherwise cancel current line
        '\x03' => {
            if let Some((lo, hi)) = selected_range(&shell) {
                let copied: String = shell.current_line.chars().skip(lo).take(hi - lo).collect();
                shell.clipboard = copied;
                shell.select_start = None;
                shell.select_end = None;
                drop(shell);
                redraw_line();
            } else {
                shell.current_line.clear();
                shell.cursor_pos = 0;
                shell.select_start = None;
                shell.select_end = None;
                drop(shell);
                println!("^C");
                print_prompt();
            }
        }
        
        // Ctrl+X — cut selection to clipboard
        '\x18' => {
            if let (Some(s), Some(e)) = (shell.select_start, shell.select_end) {
                let (lo, hi) = if s <= e { (s, e) } else { (e, s) };
                let hi = hi.min(shell.current_line.len());
                let cut: String = shell.current_line.chars().skip(lo).take(hi - lo).collect();
                shell.clipboard = cut;
                shell.current_line.drain(lo..hi);
                shell.cursor_pos = lo;
                shell.select_start = None;
                shell.select_end = None;
                drop(shell);
                redraw_line();
            }
        }
        
        // Ctrl+V — paste clipboard at cursor
        '\x16' => {
            let clip = shell.clipboard.clone();
            if !clip.is_empty() && shell.current_line.len() + clip.len() < COMMAND_BUFFER_SIZE {
                let pos = if let Some((lo, hi)) = selected_range(&shell) {
                    shell.current_line.drain(lo..hi);
                    lo
                } else {
                    shell.cursor_pos
                };
                for (i, ch) in clip.chars().enumerate() {
                    shell.current_line.insert(pos + i, ch);
                }
                shell.cursor_pos = pos + clip.len();
                shell.select_start = None;
                shell.select_end = None;
                drop(shell);
                redraw_line();
            }
        }
        
        // Ctrl+A — select all
        '\x01' => {
            let len = shell.current_line.len();
            shell.select_start = Some(0);
            shell.select_end = Some(len);
            shell.cursor_pos = len;
            drop(shell);
            redraw_line();
        }
        
        // Ctrl+L - clear screen
        '\x0c' => {
            drop(shell);
            crate::drivers::vga::WRITER.lock().clear_screen();
            crate::console::print_welcome();
            print_prompt();
            redraw_line();
        }
        
        // Regular characters
        c if c.is_ascii_graphic() || c == ' ' => {
            if shell.current_line.len() < COMMAND_BUFFER_SIZE {
                let pos = if let Some((lo, hi)) = selected_range(&shell) {
                    shell.current_line.drain(lo..hi);
                    lo
                } else {
                    shell.cursor_pos
                };
                shell.current_line.insert(pos, c);
                shell.cursor_pos = pos + 1;
                shell.select_start = None;
                shell.select_end = None;
                drop(shell);
                redraw_line();
            }
        }
        
        _ => {}
    }
}

/// Dispatch a completed password to the waiting action.
fn process_password_action(action: PendingPasswordAction, password: &str) {
    match action {
        PendingPasswordAction::None => {}
        PendingPasswordAction::Login(username)  => commands::do_login(&username, password),
        PendingPasswordAction::Su(username)     => commands::do_su_with_password(&username, password),
        PendingPasswordAction::Sudo(cmd_args)   => commands::do_sudo_run(password, &cmd_args),
        PendingPasswordAction::PasswdNew(uname) => commands::do_passwd_set(&uname, password),
    }
}

/// Handle special key
pub fn handle_special_key(key: KeyCode) {
    let mut shell = SHELL.lock();
    
    match key {
        // Arrow up - previous history
        KeyCode::ArrowUp => {
            if shell.history_pos > 0 {
                shell.history_pos -= 1;
                if let Some(cmd) = shell.history.get(shell.history_pos) {
                    shell.current_line = cmd.clone();
                    shell.cursor_pos = shell.current_line.len();
                    drop(shell);
                    redraw_line();
                }
            }
        }
        
        // Arrow down - next history
        KeyCode::ArrowDown => {
            if shell.history_pos < shell.history.len() {
                shell.history_pos += 1;
                if shell.history_pos == shell.history.len() {
                    shell.current_line.clear();
                } else if let Some(cmd) = shell.history.get(shell.history_pos) {
                    shell.current_line = cmd.clone();
                }
                shell.cursor_pos = shell.current_line.len();
                drop(shell);
                redraw_line();
            }
        }
        
        // Arrow left - move cursor (Shift extends selection)
        KeyCode::ArrowLeft => {
            let shift = crate::drivers::keyboard::get_modifiers().shift;
            if shell.cursor_pos > 0 {
                if shift {
                    // Start or extend selection backwards
                    if shell.select_start.is_none() {
                        shell.select_start = Some(shell.cursor_pos);
                    }
                    shell.cursor_pos -= 1;
                    shell.select_end = Some(shell.cursor_pos);
                } else {
                    shell.cursor_pos -= 1;
                    shell.select_start = None;
                    shell.select_end = None;
                }
                drop(shell);
                redraw_line();
                return;
            }
        }
        
        // Arrow right - move cursor (Shift extends selection)
        KeyCode::ArrowRight => {
            let shift = crate::drivers::keyboard::get_modifiers().shift;
            if shell.cursor_pos < shell.current_line.len() {
                if shift {
                    if shell.select_start.is_none() {
                        shell.select_start = Some(shell.cursor_pos);
                    }
                    shell.cursor_pos += 1;
                    shell.select_end = Some(shell.cursor_pos);
                } else {
                    shell.cursor_pos += 1;
                    shell.select_start = None;
                    shell.select_end = None;
                }
                drop(shell);
                redraw_line();
                return;
            }
        }
        
        // Home - beginning of line
        KeyCode::Home => {
            let shift = crate::drivers::keyboard::get_modifiers().shift;
            if shift {
                if shell.select_start.is_none() {
                    shell.select_start = Some(shell.cursor_pos);
                }
                shell.select_end = Some(0);
            } else {
                shell.select_start = None;
                shell.select_end = None;
            }
            shell.cursor_pos = 0;
            drop(shell);
            redraw_line();
            return;
        }
        
        // End - end of line
        KeyCode::End => {
            let shift = crate::drivers::keyboard::get_modifiers().shift;
            let end = shell.current_line.len();
            if shift {
                if shell.select_start.is_none() {
                    shell.select_start = Some(shell.cursor_pos);
                }
                shell.select_end = Some(end);
            } else {
                shell.select_start = None;
                shell.select_end = None;
            }
            shell.cursor_pos = end;
            drop(shell);
            redraw_line();
            return;
        }
        
        // Delete
        KeyCode::Delete => {
            if let Some((lo, hi)) = selected_range(&shell) {
                shell.current_line.drain(lo..hi);
                shell.cursor_pos = lo;
                shell.select_start = None;
                shell.select_end = None;
                drop(shell);
                redraw_line();
            } else {
                let pos = shell.cursor_pos;
                if pos < shell.current_line.len() {
                    shell.current_line.remove(pos);
                    drop(shell);
                    redraw_line();
                }
            }
        }
        
        _ => {}
    }
}

/// Redraw current line and position the VGA hardware cursor at cursor_pos.
fn redraw_line() {
    let (line, cursor_pos, selection) = {
        let shell = SHELL.lock();
        (shell.current_line.clone(), shell.cursor_pos, selected_range(&shell))
    };

    // Move to start of line, reprint prompt + full line content.
    print!("\r");
    let prompt_len = print_prompt_inline();
    print_line_with_selection(&line, selection);
    print!("\x1b[K");

    // Now move the VGA hardware cursor to the correct position.
    // The writer row is tracked inside WRITER; we only need to adjust col.
    {
        let mut writer = crate::drivers::vga::WRITER.lock();
        let row = writer.row();
        // cursor col = start-of-line col (0 after \r) + prompt length + cursor_pos
        let target_col = core::cmp::min(prompt_len + cursor_pos, crate::drivers::vga::SCREEN_WIDTH - 1);
        writer.set_col(target_col);
        drop(writer);
        crate::drivers::vga::set_cursor(row, target_col);
    }
}

fn print_line_with_selection(line: &str, selection: Option<(usize, usize)>) {
    let mut inverse = false;
    let (lo, hi) = selection.unwrap_or((usize::MAX, usize::MAX));

    for (idx, ch) in line.chars().enumerate() {
        if idx == lo && lo < hi {
            print!("\x1b[7m");
            inverse = true;
        }
        if idx == hi && inverse {
            print!("\x1b[27m");
            inverse = false;
        }
        print!("{}", ch);
    }

    if inverse {
        print!("\x1b[27m");
    }
}

/// Print prompt inline (no newline) — used by redraw_line.
/// Returns the number of characters printed (so callers can track column offset).
fn print_prompt_inline() -> usize {
    print_prompt_colored(false)
}

/// Execute command
fn execute_command(input: &str) {
    let input = input.trim();
    if input.is_empty() {
        return;
    }
    
    // Expand environment variables
    let expanded = expand_variables(input);

    // Output redirection (`cmd > file`, `cmd >> file`): run the command with the
    // console captured and write what it printed to the file. Covers builtins,
    // which print synchronously; a launched /bin program runs asynchronously and
    // keeps printing to the console (pipes and redirection of programs are
    // handled by the GUI terminal).
    let (expanded, redirect) = match split_redirect(&expanded) {
        Ok(r) => r,
        Err(msg) => {
            println!("{}", msg);
            return;
        }
    };
    if let Some((path, append)) = redirect {
        if matches!(split_redirect(&expanded), Ok((_, Some(_))) | Err(_)) {
            println!("only one output redirection is supported");
            return;
        }
        crate::drivers::vga::capture_begin();
        execute_command(&expanded);
        let out = crate::drivers::vga::capture_take().unwrap_or_default();
        if let Err(msg) = commands::write_redirect(&path, append, out.as_bytes()) {
            println!("{}: {}", path, msg);
        }
        return;
    }
    
    // Split command and arguments
    let parts: Vec<&str> = expanded.split_whitespace().collect();
    if parts.is_empty() {
        return;
    }
    let command = parts[0];
    let args: Vec<String> = parts[1..].iter().map(|s| String::from(*s)).collect();
    
    // Check for alias
    let (final_cmd, final_args): (String, Vec<String>) = {
        let shell = SHELL.lock();
        if let Some(alias_value) = shell.aliases.get(command) {
            // Expand alias
            let alias_parts: Vec<&str> = alias_value.split_whitespace().collect();
            let alias_cmd = String::from(alias_parts[0]);
            let mut alias_args: Vec<String> = alias_parts[1..].iter().map(|s| String::from(*s)).collect();
            // Append original args after alias args
            for arg in args.iter() {
                alias_args.push(arg.clone());
            }
            (alias_cmd, alias_args)
        } else {
            (String::from(command), args)
        }
    };
    
    // Convert back to &str for execute
    let args_refs: Vec<&str> = final_args.iter().map(|s: &String| s.as_str()).collect();
    
    // Update PWD environment variable
    {
        let mut shell = SHELL.lock();
        let cwd = shell.current_dir.clone();
        shell.env_vars.insert(String::from("PWD"), cwd);
    }
    
    // Execute command. Commands that queue user processes request a safe
    // post-IRQ Ring 3 dispatch.
    commands::execute(&final_cmd, &args_refs);
}

/// Strip a `> file` / `>> file` (also `>file`) redirection from a command line.
/// Returns the remaining command and `Some((target, append))` if one was found.
fn split_redirect(line: &str) -> Result<(String, Option<(String, bool)>), &'static str> {
    let toks: Vec<&str> = line.split_whitespace().collect();
    let Some(idx) = toks.iter().position(|t| t.starts_with('>')) else {
        return Ok((String::from(line), None));
    };
    let tok = toks[idx];
    let (append, inline) = if let Some(rest) = tok.strip_prefix(">>") {
        (true, rest)
    } else {
        (false, &tok[1..])
    };
    let (target, used) = if !inline.is_empty() {
        (inline, 1)
    } else if let Some(next) = toks.get(idx + 1) {
        (*next, 2)
    } else {
        return Err("syntax error: missing redirection target");
    };
    if target.starts_with('>') {
        return Err("syntax error near `>'");
    }
    let mut rest: Vec<&str> = Vec::new();
    rest.extend_from_slice(&toks[..idx]);
    rest.extend_from_slice(&toks[idx + used..]);
    if rest.is_empty() {
        return Err("syntax error: missing command");
    }
    Ok((rest.join(" "), Some((String::from(target), append))))
}

/// Expand environment variables in a string ($VAR or ${VAR})
fn expand_variables(input: &str) -> String {
    let shell = SHELL.lock();
    let mut result = String::new();
    let mut chars = input.chars().peekable();
    
    while let Some(c) = chars.next() {
        if c == '$' {
            // Check for ${VAR} or $VAR
            if chars.peek() == Some(&'{') {
                chars.next(); // consume '{'
                let mut var_name = String::new();
                while let Some(&nc) = chars.peek() {
                    if nc == '}' {
                        chars.next(); // consume '}'
                        break;
                    }
                    var_name.push(chars.next().unwrap());
                }
                if let Some(value) = get_var_value(&shell, &var_name) {
                    result.push_str(&value);
                }
            } else {
                // $VAR format
                let mut var_name = String::new();
                while let Some(&nc) = chars.peek() {
                    if nc.is_alphanumeric() || nc == '_' {
                        var_name.push(chars.next().unwrap());
                    } else {
                        break;
                    }
                }
                if !var_name.is_empty() {
                    if let Some(value) = get_var_value(&shell, &var_name) {
                        result.push_str(&value);
                    }
                } else {
                    result.push('$');
                }
            }
        } else {
            result.push(c);
        }
    }
    
    result
}

/// Get variable value from shell or special vars
fn get_var_value(shell: &ShellState, name: &str) -> Option<String> {
    match name {
        "PWD" => Some(shell.current_dir.clone()),
        "OLDPWD" => Some(shell.previous_dir.clone()),
        "?" => Some(String::from("0")), // Last exit code (always 0 for now)
        "RANDOM" => {
            // Simple pseudo-random using ticks
            let ticks = crate::kernel::interrupts::get_ticks();
            Some(format!("{}", ticks % 32768))
        }
        _ => shell.env_vars.get(name).cloned(),
    }
}
