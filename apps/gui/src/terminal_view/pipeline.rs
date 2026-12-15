//! Pipelines and I/O redirection for the GUI terminal.
//!
//! A command line containing an unquoted `|`, `<`, `>`, `>>`, `2>`, `2>>` or
//! `2>&1` is tokenized here (respecting '…', "…" and `\` escapes), split into
//! stages, and launched with `sys::term_spawn_ex`: the terminal creates the
//! pipes, opens redirect targets itself (`O_CREAT|O_TRUNC` / `O_APPEND` /
//! `O_RDONLY`), passes the fds as each child's stdin/stdout/stderr, then closes
//! its own copies so EOF propagates. The final stage's output (and every
//! stage's un-redirected stderr) streams to the screen as for a single command.
//!
//! A stage that is not an ELF program (`ENOEXEC`) runs as a kernel-shell builtin
//! via `shell_exec`; its captured output goes to that stage's stdout target (a
//! file, the next pipe — up to one pipe buffer — or the screen). Lines without
//! any operator never reach this module, so plain commands behave as before.

use alloc::string::String;
use alloc::vec::Vec;

use super::*;
use crate::i18n::trf;

/// One pipe's capacity in the kernel; a builtin's output written into a fresh
/// pipe is capped to this so the (single-threaded) terminal never blocks.
const PIPE_BUF_CAP: usize = 64 * 1024;

/// `ENOEXEC`: the stage didn't resolve to an ELF program.
const ENOEXEC: i64 = -8;

#[derive(Clone, PartialEq, Eq)]
enum Tok {
    Word(String),
    Pipe,
    In,        // <
    Out,       // >
    Append,    // >>
    Err,       // 2>
    ErrAppend, // 2>>
    ErrToOut,  // 2>&1
}

#[derive(Default)]
struct Stage {
    argv: Vec<String>,
    stdin: Option<String>,
    stdout: Option<(String, bool)>, // (path, append)
    stderr: Option<(String, bool)>,
    err_to_out: bool,
}

/// Split a command line into words and operators. Returns None on an
/// unterminated quote.
fn tokenize(line: &str) -> Option<Vec<Tok>> {
    let chars: Vec<char> = line.chars().collect();
    let mut toks = Vec::new();
    let mut word = String::new();
    let mut in_word = false; // a word has started (even an empty quoted one)
    let mut i = 0;
    while i < chars.len() {
        let c = chars[i];
        match c {
            '\'' => {
                in_word = true;
                i += 1;
                loop {
                    let ch = *chars.get(i)?;
                    i += 1;
                    if ch == '\'' {
                        break;
                    }
                    word.push(ch);
                }
                continue;
            }
            '"' => {
                in_word = true;
                i += 1;
                loop {
                    let ch = *chars.get(i)?;
                    i += 1;
                    if ch == '"' {
                        break;
                    }
                    if ch == '\\' && matches!(chars.get(i), Some('"') | Some('\\')) {
                        word.push(chars[i]);
                        i += 1;
                        continue;
                    }
                    word.push(ch);
                }
                continue;
            }
            '\\' => {
                in_word = true;
                if let Some(&next) = chars.get(i + 1) {
                    word.push(next);
                    i += 2;
                } else {
                    i += 1;
                }
                continue;
            }
            c if c.is_whitespace() => {
                if in_word {
                    toks.push(Tok::Word(core::mem::take(&mut word)));
                    in_word = false;
                }
                i += 1;
                continue;
            }
            '|' | '<' | '>' => {}
            '2' if !in_word && chars.get(i + 1) == Some(&'>') => {
                // `2>`, `2>>`, `2>&1` (only when `2` starts a word).
                if chars.get(i + 2) == Some(&'&') && chars.get(i + 3) == Some(&'1') {
                    toks.push(Tok::ErrToOut);
                    i += 4;
                } else if chars.get(i + 2) == Some(&'>') {
                    toks.push(Tok::ErrAppend);
                    i += 3;
                } else {
                    toks.push(Tok::Err);
                    i += 2;
                }
                continue;
            }
            _ => {
                in_word = true;
                word.push(c);
                i += 1;
                continue;
            }
        }
        // An operator: it ends the current word.
        if in_word {
            toks.push(Tok::Word(core::mem::take(&mut word)));
            in_word = false;
        }
        match c {
            '|' => {
                toks.push(Tok::Pipe);
                i += 1;
            }
            '<' => {
                toks.push(Tok::In);
                i += 1;
            }
            _ => {
                if chars.get(i + 1) == Some(&'>') {
                    toks.push(Tok::Append);
                    i += 2;
                } else {
                    toks.push(Tok::Out);
                    i += 1;
                }
            }
        }
    }
    if in_word {
        toks.push(Tok::Word(word));
    }
    Some(toks)
}

/// True if `line` uses any pipe/redirection operator outside quotes — the only
/// lines the terminal routes through the pipeline launcher.
pub(super) fn has_operators(line: &str) -> bool {
    match tokenize(line) {
        Some(toks) => toks.iter().any(|t| !matches!(t, Tok::Word(_))),
        None => false,
    }
}

/// Group tokens into stages. Err(catalog key of the message) on a syntax error.
fn parse(toks: Vec<Tok>) -> Result<Vec<Stage>, &'static str> {
    let mut stages = Vec::new();
    let mut cur = Stage::default();
    let mut it = toks.into_iter();
    while let Some(t) = it.next() {
        match t {
            Tok::Word(w) => cur.argv.push(w),
            Tok::Pipe => {
                if cur.argv.is_empty() {
                    return Err("term.err.syntax_pipe");
                }
                stages.push(core::mem::take(&mut cur));
            }
            Tok::ErrToOut => cur.err_to_out = true,
            op => {
                let Some(Tok::Word(target)) = it.next() else {
                    return Err("term.err.syntax_target");
                };
                match op {
                    Tok::In => cur.stdin = Some(target),
                    Tok::Out => cur.stdout = Some((target, false)),
                    Tok::Append => cur.stdout = Some((target, true)),
                    Tok::Err => {
                        cur.stderr = Some((target, false));
                        cur.err_to_out = false;
                    }
                    Tok::ErrAppend => {
                        cur.stderr = Some((target, true));
                        cur.err_to_out = false;
                    }
                    _ => {}
                }
            }
        }
    }
    if cur.argv.is_empty() {
        return Err("term.err.syntax_cmd");
    }
    stages.push(cur);
    Ok(stages)
}

fn cpath(p: &str) -> Vec<u8> {
    let mut v = Vec::with_capacity(p.len() + 1);
    v.extend_from_slice(p.as_bytes());
    v.push(0);
    v
}

/// Open a redirect target; returns the fd or the negative errno.
fn open_target(path: &str, write: bool, append: bool) -> i64 {
    let flags = if !write {
        sys::O_RDONLY
    } else if append {
        sys::O_WRONLY | sys::O_CREAT | sys::O_APPEND
    } else {
        sys::O_WRONLY | sys::O_CREAT | sys::O_TRUNC
    };
    sys::open(&cpath(path), flags, 0o644)
}

impl Terminal {
    /// Launch a command line containing pipes and/or redirections.
    pub(super) fn run_pipeline(&mut self, cmd: &str) {
        let red = Style { fg: 1, bg: -1, bold: false, inverse: false };
        let stages = match tokenize(cmd).ok_or("term.err.syntax_quote").and_then(parse) {
            Ok(s) => s,
            Err(key) => {
                self.push_styled(tr(key), red);
                return;
            }
        };
        let n = stages.len();

        // Every fd the terminal opens for the pipeline; all closed after launch.
        let mut owned: Vec<i64> = Vec::new();

        // Pipes between consecutive stages: pipes[i] connects stage i -> i+1.
        let mut pipes: Vec<[i32; 2]> = Vec::new();
        for _ in 1..n {
            let mut fds = [-1i32; 2];
            if sys::pipe(&mut fds) < 0 {
                self.push_styled(tr("term.err.pipe"), red);
                close_all(&owned);
                return;
            }
            owned.push(fds[0] as i64);
            owned.push(fds[1] as i64);
            pipes.push(fds);
        }

        // Resolve every stage's stdio fds (-1 = default terminal capture).
        let mut stdio: Vec<[i32; 3]> = Vec::with_capacity(n);
        for (i, st) in stages.iter().enumerate() {
            let mut fds = [-1i32; 3];
            if i > 0 {
                fds[0] = pipes[i - 1][0];
            }
            if i + 1 < n {
                fds[1] = pipes[i][1];
            }
            if let Some(path) = &st.stdin {
                let fd = open_target(path, false, false);
                if fd < 0 {
                    self.push_styled(&trf("term.err.no_file", path), red);
                    close_all(&owned);
                    return;
                }
                owned.push(fd);
                fds[0] = fd as i32;
            }
            if let Some((path, append)) = &st.stdout {
                let fd = open_target(path, true, *append);
                if fd < 0 {
                    self.push_styled(&trf("term.err.write", path), red);
                    close_all(&owned);
                    return;
                }
                owned.push(fd);
                fds[1] = fd as i32;
            }
            if let Some((path, append)) = &st.stderr {
                let fd = open_target(path, true, *append);
                if fd < 0 {
                    self.push_styled(&trf("term.err.write", path), red);
                    close_all(&owned);
                    return;
                }
                owned.push(fd);
                fds[2] = fd as i32;
            } else if st.err_to_out {
                fds[2] = fds[1];
            }
            stdio.push(fds);
        }

        // Launch the stages left to right.
        let mut pids: Vec<u64> = Vec::new();
        let mut final_pid: Option<u64> = None;
        let mut input_pid = 0u64;
        for (i, st) in stages.iter().enumerate() {
            let mut argv: Vec<u8> = Vec::new();
            for (k, a) in st.argv.iter().enumerate() {
                let a = if k == 0 && matches!(a.as_str(), "nano" | "vi" | "vim") { "edit" } else { a.as_str() };
                argv.extend_from_slice(a.as_bytes());
                argv.push(0);
            }
            super::child::prepare_child_env();
            let r = sys::term_spawn_ex(&argv, &stdio[i]);
            if r > 0 {
                let pid = r as u64;
                pids.push(pid);
                if i + 1 == n {
                    final_pid = Some(pid);
                }
                if i == 0 && stdio[i][0] < 0 {
                    input_pid = pid;
                }
            } else if r == ENOEXEC {
                self.run_builtin_stage(&st.argv, stdio[i][1]);
            } else {
                let msg = alloc::format!("{} {}", trf("term.err.exec", &st.argv[0]), trf("term.err.code", &alloc::format!("{}", r)));
                self.push_styled(&msg, red);
            }
        }

        // Drop the terminal's copies so each reader sees EOF when its writers exit.
        close_all(&owned);

        if pids.is_empty() {
            self.flush_pending();
            return;
        }
        // The stage whose exit status is reported: the last one if it is a
        // program, else the last program stage.
        let primary = final_pid.unwrap_or(*pids.last().unwrap());
        let others: Vec<u64> = pids.into_iter().filter(|p| *p != primary).collect();
        self.running = Some(Child { pid: primary, others, input: input_pid });
        self.job = stages.first().and_then(|s| s.argv.first()).map(|a| String::from(super::child::job_label(a))).unwrap_or_default();
    }

    /// Run a non-ELF pipeline stage through the kernel shell and route its
    /// output to `out_fd` (-1 = the screen).
    fn run_builtin_stage(&mut self, argv: &[String], out_fd: i32) {
        let mut line = String::new();
        for (k, a) in argv.iter().enumerate() {
            if k > 0 {
                line.push(' ');
            }
            line.push_str(a);
        }
        if out_fd < 0 {
            self.run_builtin(&line);
            return;
        }
        let n = sys::shell_exec(line.as_bytes(), &mut self.out_buf);
        let n = n.min(PIPE_BUF_CAP).min(self.out_buf.len());
        if n > 0 {
            sys::write(out_fd as i64, &self.out_buf[..n]);
        }
    }

    /// Drain the non-primary stages of a running pipeline (their stderr reaches
    /// the screen) and forget the ones that have exited. Returns true if any
    /// output was shown.
    pub(super) fn poll_pipeline_others(&mut self) -> bool {
        let Some(mut others) = self.running.as_mut().map(|c| core::mem::take(&mut c.others)) else {
            return false;
        };
        let mut dirty = false;
        others.retain(|&pid| {
            let mut status = TermStatus::zeroed();
            let n = sys::term_poll(pid, &mut self.poll_buf, &mut status);
            if n > 0 {
                let buf = core::mem::take(&mut self.poll_buf);
                self.ingest(&buf[..n]);
                self.poll_buf = buf;
                dirty = true;
            }
            !(status.alive == 0 && n == 0)
        });
        if let Some(c) = self.running.as_mut() {
            c.others = others;
        }
        dirty
    }

    /// The primary stage finished: stop any stage still running (there is no
    /// SIGPIPE, so a producer could otherwise outlive its consumer), then drain
    /// and release their job records.
    pub(super) fn reap_pipeline_others(&mut self, others: Vec<u64>) {
        for &pid in &others {
            sys::kill(pid);
        }
        for pid in others {
            for _ in 0..64 {
                let mut status = TermStatus::zeroed();
                let n = sys::term_poll(pid, &mut self.poll_buf, &mut status);
                if n > 0 {
                    let buf = core::mem::take(&mut self.poll_buf);
                    self.ingest(&buf[..n]);
                    self.poll_buf = buf;
                }
                if status.alive == 0 && n == 0 {
                    break;
                }
            }
        }
    }

    /// Ctrl-C on a pipeline: kill every stage.
    pub(super) fn kill_running(&mut self) {
        if let Some(c) = self.running.as_ref() {
            sys::kill(c.pid);
            for &pid in &c.others {
                sys::kill(pid);
            }
        }
    }
}

fn close_all(fds: &[i64]) {
    for &fd in fds {
        sys::close(fd);
    }
}
