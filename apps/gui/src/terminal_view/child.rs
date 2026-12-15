//! `Terminal` command execution: builtins (cd/pwd), real child processes,
//! and the cooperative ping/DNS helpers.

use alloc::string::String;
use alloc::vec::Vec;
use core::sync::atomic::{AtomicBool, Ordering};

use super::*;

/// The terminal's own environment (kept in the kernel per process) has been
/// seeded with HOME/PATH/USER/LANG/PWD.
static ENV_SEEDED: AtomicBool = AtomicBool::new(false);

/// Seed this terminal process's environment once: children launched with
/// `term_spawn`/`term_spawn_ex` inherit it (the kernel copies the caller's
/// block onto the child's stack and into its own block).
fn seed_env() {
    if ENV_SEEDED.swap(true, Ordering::Relaxed) {
        return;
    }
    let info = sys::session_info();
    let n = info.username.iter().position(|&b| b == 0).unwrap_or(info.username.len());
    let user = core::str::from_utf8(&info.username[..n]).unwrap_or("");
    let user = if user.is_empty() { "root" } else { user };
    let home = if info.uid == 0 { String::from("/") } else { alloc::format!("/Users/{}", user) };
    let mut buf = [0u8; 256];
    let set_default = |k: &[u8], v: &[u8], buf: &mut [u8; 256]| {
        if sys::getenv(k, buf).is_none() {
            sys::setenv(k, v);
        }
    };
    set_default(b"HOME", home.as_bytes(), &mut buf);
    set_default(b"PATH", b"/System/bin", &mut buf);
    set_default(b"USER", user.as_bytes(), &mut buf);
    set_default(b"SHELL", b"/Applications/terminal", &mut buf);
    set_default(b"TERM", b"xterm-256color", &mut buf);
    let lang = match crate::i18n::locale().tag() {
        "fr" => "fr_FR.UTF-8",
        "ar" => "ar_SA.UTF-8",
        _ => "en_US.UTF-8",
    };
    set_default(b"LANG", lang.as_bytes(), &mut buf);
}

/// Keep `PWD` in step with the kernel cwd before launching a child.
fn sync_pwd() {
    let mut buf = [0u8; 256];
    let r = sys::getcwd(&mut buf);
    if r > 0 {
        let end = buf[..r as usize].iter().position(|&b| b == 0).unwrap_or(r as usize);
        let cwd: Vec<u8> = buf[..end].to_vec();
        sys::setenv(b"PWD", &cwd);
    }
}

/// Seed the environment and refresh PWD; called before every child launch.
pub(super) fn prepare_child_env() {
    seed_env();
    sync_pwd();
}

/// Expand `$VAR` / `${VAR}` from the environment outside single quotes.
fn expand_vars(line: &str) -> String {
    if !line.contains('$') {
        return String::from(line);
    }
    let b = line.as_bytes();
    let mut out = String::with_capacity(line.len());
    let mut i = 0;
    let mut in_single = false;
    while i < b.len() {
        let c = b[i];
        if c == b'\'' {
            in_single = !in_single;
        }
        if c == b'$' && !in_single && i + 1 < b.len() {
            let (name, next) = if b[i + 1] == b'{' {
                match line[i + 2..].find('}') {
                    Some(end) => (&line[i + 2..i + 2 + end], i + 3 + end),
                    None => ("", i + 1),
                }
            } else {
                let mut j = i + 1;
                while j < b.len() && (b[j].is_ascii_alphanumeric() || b[j] == b'_') {
                    j += 1;
                }
                (&line[i + 1..j], j)
            };
            if !name.is_empty() {
                let mut buf = [0u8; 1024];
                if let Some(v) = sys::getenv(name.as_bytes(), &mut buf) {
                    out.push_str(core::str::from_utf8(v).unwrap_or(""));
                }
                i = next;
                continue;
            }
        }
        // Copy one UTF-8 scalar.
        let ch_len = match c {
            0x00..=0x7f => 1,
            0xc0..=0xdf => 2,
            0xe0..=0xef => 3,
            _ => 4,
        };
        let end = (i + ch_len).min(b.len());
        out.push_str(core::str::from_utf8(&b[i..end]).unwrap_or(""));
        i = end;
    }
    out
}

impl Terminal {
    /// `env` / bare `export`: list the environment.
    pub(super) fn builtin_env(&mut self) {
        seed_env();
        let mut buf = [0u8; sys::ENV_MAX_BYTES];
        let n = sys::environ(&mut buf);
        if n <= 0 {
            return;
        }
        let n = (n as usize).min(buf.len());
        let lines: Vec<String> = sys::env_entries(&buf[..n])
            .map(|(k, v)| alloc::format!("{}={}", String::from_utf8_lossy(k), String::from_utf8_lossy(v)))
            .collect();
        for l in lines {
            self.push_line(&l);
        }
    }

    /// `export K=V ...` (no args = list) and `unset K ...`.
    pub(super) fn builtin_export(&mut self, args: &str, unset: bool) {
        seed_env();
        let args = args.trim();
        if args.is_empty() {
            if !unset {
                self.builtin_env();
            }
            return;
        }
        for tok in args.split_whitespace() {
            if unset {
                sys::unsetenv(tok.as_bytes());
                continue;
            }
            match tok.split_once('=') {
                Some((k, v)) if !k.is_empty() => {
                    let v = v.trim_matches('"').trim_matches('\'');
                    if sys::setenv(k.as_bytes(), v.as_bytes()) < 0 {
                        self.push_line(&crate::i18n::trf("term.err.export", k));
                    }
                }
                _ => {
                    // `export NAME` with no value: keep it if already set.
                    let mut buf = [0u8; 256];
                    if sys::getenv(tok.as_bytes(), &mut buf).is_none() {
                        sys::setenv(tok.as_bytes(), b"");
                    }
                }
            }
        }
    }

    /// Run a command synchronously through the kernel shell, routing its captured
    /// output through the VT parser so ANSI color is honored, then flush.
    pub(super) fn run_builtin(&mut self, cmd: &str) {
        let n = sys::shell_exec(cmd.as_bytes(), &mut self.out_buf);
        let buf = core::mem::take(&mut self.out_buf);
        self.ingest(&buf[..n]);
        self.out_buf = buf;
        // A builtin like `passwd`/`su`/`login` may have entered the kernel shell's
        // interactive password mode (it printed a prompt and is now collecting
        // masked input). If so, route subsequent keystrokes to the shell and keep
        // the (newline-less) prompt in `pending` so the masked `*` continues it.
        self.shell_await = sys::shell_interactive();
        if !self.shell_await {
            // Builtins are line-oriented; commit any partial trailing line.
            self.flush_pending();
        }
    }

    pub(super) fn builtin_cd(&mut self, args: &str) {
        seed_env();
        let target = args.trim();
        let mut home_buf = [0u8; 256];
        let home = sys::getenv(b"HOME", &mut home_buf)
            .and_then(|h| core::str::from_utf8(h).ok())
            .filter(|h| !h.is_empty())
            .map(String::from)
            .unwrap_or_else(|| String::from("/"));
        let target = if target.is_empty() || target == "~" { home.as_str() } else { target };
        let mut path = String::from(target);
        path.push('\0');
        let r = sys::chdir(path.as_bytes());
        if r < 0 {
            self.push_line(&crate::i18n::trf("term.err.cd", target));
        } else {
            sync_pwd();
        }
    }

    pub(super) fn builtin_pwd(&mut self) {
        let mut buf = [0u8; 256];
        let r = sys::getcwd(&mut buf);
        if r > 0 {
            let cwd = String::from_utf8_lossy(&buf[..r as usize]);
            self.push_line(&cwd);
        } else {
            self.push_line("/");
        }
    }

    /// Execute the entered command line.
    pub(super) fn run(&mut self, raw: &str) {
        let cmd = raw.trim();
        seed_env();
        // Echo the command with the prompt colored.
        let mut echo = styled("$ ", Style { fg: -1, bg: -1, bold: true, inverse: false });
        echo.extend(styled(cmd, DEFAULT_STYLE));
        self.push_line_owned(echo);
        if cmd.is_empty() {
            return;
        }

        if cmd == "clear" || cmd == "cls" {
            self.clear_scrollback();
            return;
        }
        // `exit` / `logout` end THIS shell session: close the tab (the last tab
        // closes the window). Never forwarded to the kernel shell, whose `exit`
        // means halt — typing it in a terminal must not power the machine off.
        // (`shutdown` / `reboot` still do what they say.)
        let word = cmd.split_whitespace().next().unwrap_or("");
        if matches!(word, "exit" | "logout" | "quit") {
            self.host_action = Some(super::HostAction::CloseTab);
            return;
        }
        // Environment builtins act on this terminal's own environment, which
        // every child it launches inherits.
        if cmd == "env" || cmd == "printenv" {
            self.builtin_env();
            return;
        }
        if cmd == "export" || cmd.starts_with("export ") {
            self.builtin_export(cmd.strip_prefix("export").unwrap_or(""), false);
            return;
        }
        if cmd == "unset" || cmd.starts_with("unset ") {
            self.builtin_export(cmd.strip_prefix("unset").unwrap_or(""), true);
            return;
        }
        let expanded = expand_vars(cmd);
        let cmd = expanded.as_str();
        // Pipes / redirections (`a | b`, `> f`, `>> f`, `< f`, `2> f`, `2>&1`).
        // Lines without an unquoted operator take the unchanged paths below.
        if super::pipeline::has_operators(cmd) {
            self.run_pipeline(cmd);
            return;
        }
        if cmd == "cd" || cmd.starts_with("cd ") {
            let args = cmd.strip_prefix("cd").unwrap_or("");
            self.builtin_cd(args);
            return;
        }
        if cmd == "pwd" {
            self.builtin_pwd();
            return;
        }
        if cmd == "ping" || cmd.starts_with("ping ") {
            self.start_ping(cmd.strip_prefix("ping").unwrap_or("").trim());
            return;
        }

        // The kernel shell aliases nano/vi/vim to the standalone `/bin/edit` ELF,
        // but only the synchronous (uncaptured) builtin path knows that. Rewrite
        // the leading token here so they launch as a real, captured `term_spawn`
        // child — giving the GUI terminal the same full-screen editor as `edit`.
        let spawn_line = rewrite_editor_alias(cmd);
        prepare_child_env();
        let r = sys::term_spawn(spawn_line.as_bytes());
        if r > 0 {
            self.running = Some(Child { pid: r as u64, others: Vec::new(), input: r as u64 });
            self.job = String::from(job_label(&spawn_line));
        } else {
            self.run_builtin(cmd);
        }
    }

    pub(super) fn start_ping(&mut self, args: &str) {
        let toks: Vec<&str> = args.split_whitespace().collect();
        let mut count = 4u32;
        let mut host = "";
        let mut i = 0;
        while i < toks.len() {
            if toks[i] == "-c" {
                count = toks.get(i + 1).and_then(|s| s.parse().ok()).unwrap_or(4);
                i += 2;
            } else if toks[i] == "-t" || toks[i] == "--ttl" {
                i += 2;
            } else {
                host = toks[i];
                i += 1;
            }
        }
        if host.is_empty() {
            self.push_line(crate::i18n::tr("term.err.ping_usage"));
            return;
        }
        let ip = if let Some(ip) = parse_ipv4(host) {
            ip
        } else {
            let mut q = String::from(host);
            q.push('\0');
            let r = sys::net_resolve(q.as_bytes());
            if r < 0 {
                self.push_line(&crate::i18n::trf("term.err.ping_resolve", host));
                return;
            }
            r as u32
        };
        self.push_line(&alloc::format!("PING {} ({}.{}.{}.{})", host, ip >> 24, (ip >> 16) & 0xff, (ip >> 8) & 0xff, ip & 0xff));
        self.ping_host = String::from(host);
        self.ping_ip = ip;
        self.ping_count = count.max(1);
        self.ping_seq = 1;
        self.ping_last = 0;
        self.ping_active = true;
    }

    pub(super) fn step_ping(&mut self) -> bool {
        if !self.ping_active || self.running.is_some() {
            return false;
        }
        let now = sys::gettime();
        if now == self.ping_last {
            return false;
        }
        self.ping_last = now;
        let seq = self.ping_seq;
        let host = self.ping_host.clone();
        let r = sys::net_ping(self.ping_ip, seq);
        let green = Style { fg: 2, bg: -1, bold: false, inverse: false };
        let red = Style { fg: 1, bg: -1, bold: false, inverse: false };
        if r >= 0 {
            let t = if r == 0 { String::from("<1") } else { alloc::format!("={}", r) };
            self.push_styled(&alloc::format!("64 bytes from {}: icmp_seq={} ttl=64 time{} ms", host, seq, t), green);
        } else {
            self.push_styled(&alloc::format!("icmp_seq={}: request timed out", seq), red);
        }
        self.ping_seq += 1;
        if self.ping_seq > self.ping_count {
            self.push_line(&alloc::format!("--- {} ping statistics ---", host));
            self.ping_active = false;
        }
        true
    }

    pub(super) fn poll_child(&mut self) -> bool {
        let Some(pid) = self.running.as_ref().map(|c| c.pid) else {
            return false;
        };
        let mut dirty = self.poll_pipeline_others();
        let mut status = TermStatus::zeroed();
        let n = sys::term_poll(pid, &mut self.poll_buf, &mut status);
        if n > 0 {
            let buf = core::mem::take(&mut self.poll_buf);
            self.ingest(&buf[..n]);
            self.poll_buf = buf;
            dirty = true;
        }
        if status.alive == 0 && n == 0 {
            let others = self.running.as_mut().map(|c| core::mem::take(&mut c.others)).unwrap_or_default();
            if !others.is_empty() {
                self.reap_pipeline_others(others);
            }
            let was_screen = self.screen.take().is_some();
            if was_screen && self.sel.map_or(false, |s| s.screen) {
                self.clear_selection();
            }
            self.bracketed_paste = false;
            self.kseq.clear();
            self.vt = Vt::Ground;
            self.cur_style = DEFAULT_STYLE;
            self.flush_pending();
            if was_screen {
                self.push_line("");
            }
            if status.exit_code != 0 {
                let red = Style { fg: 1, bg: -1, bold: false, inverse: false };
                self.push_styled(&alloc::format!("[exit {}]", status.exit_code), red);
            }
            self.running = None;
            dirty = true;
        }
        dirty
    }
}

/// The program name of a command line, for the tab label ("/bin/ls -l" → "ls").
pub(super) fn job_label(line: &str) -> &str {
    let first = line.split_whitespace().next().unwrap_or("");
    first.rsplit('/').next().unwrap_or(first)
}
