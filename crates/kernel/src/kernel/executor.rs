//! Program Executor — MikroOS (Production)
//!
//! 1. Detect program type (ELF / shebang / MKO bytecode).
//! 2. Permission-check via USER_MANAGER before executing.
//! 3. Execute shell scripts (variable expansion, exit codes, basic builtins).
//! 4. Run MKO bytecode in a sandboxed stack-VM (bounded instructions).
//! 5. Spawn ELF user-space processes via elf::create_process.
//! 6. Install built-in demo programs into /bin at boot.

use alloc::string::String;
use alloc::vec::Vec;
use alloc::vec;
use alloc::string::ToString;
use alloc::format;
use alloc::collections::BTreeMap;

include!(concat!(env!("OUT_DIR"), "/embedded_user_programs.rs"));
include!(concat!(env!("OUT_DIR"), "/embedded_assets.rs"));

// ─────────────────────────────────────────────────────────────
// Result / Error types
// ─────────────────────────────────────────────────────────────

#[derive(Debug, Clone)]
pub enum ExecError {
    PermissionDenied,
    FileNotFound(String),
    InvalidFormat(String),
    RuntimeError(String),
    Timeout,
}

impl ExecError {
    pub fn message(&self) -> String {
        match self {
            ExecError::PermissionDenied    => String::from("permission denied"),
            ExecError::FileNotFound(p)     => format!("file not found: {}", p),
            ExecError::InvalidFormat(r)    => format!("invalid format: {}", r),
            ExecError::RuntimeError(r)     => format!("runtime error: {}", r),
            ExecError::Timeout             => String::from("execution timeout"),
        }
    }
}

#[derive(Debug, Clone)]
pub enum ExecResult {
    Success(i32),
    Error(String),
    Output(String),
    /// ELF process spawned; caller gets PID.
    Process(u64),
}

impl ExecResult {
    pub fn is_ok(&self) -> bool { !matches!(self, ExecResult::Error(_)) }
    pub fn exit_code(&self) -> i32 {
        match self { ExecResult::Success(c) => *c, ExecResult::Process(_) => 0, _ => 1 }
    }
}

// ─────────────────────────────────────────────────────────────
// Program-type detection
// ─────────────────────────────────────────────────────────────

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProgramType {
    Elf,
    ShellScript,
    Bytecode,
    Unknown,
}

pub fn detect_program_type(path: &str, content: &[u8]) -> ProgramType {
    if content.len() >= 4 && content[0..4] == [0x7f, 0x45, 0x4c, 0x46] {
        return ProgramType::Elf;
    }
    if content.len() >= 4 && content[0..4] == [0x4D, 0x4B, 0x4F, 0x00] {
        return ProgramType::Bytecode;
    }
    if content.len() >= 2 && content[0] == b'#' && content[1] == b'!' {
        return ProgramType::ShellScript;
    }
    if path.ends_with(".sh")  { return ProgramType::ShellScript; }
    if path.ends_with(".mko") { return ProgramType::Bytecode;    }
    if path.ends_with(".elf") { return ProgramType::Elf;          }
    if !content.is_empty()
        && content.iter().all(|&b| b < 128 && (b >= 32 || matches!(b, b'\n'|b'\r'|b'\t')))
    {
        return ProgramType::ShellScript;
    }
    ProgramType::Unknown
}

pub fn is_elf(data: &[u8]) -> bool {
    data.len() >= 4 && data[0..4] == [0x7f, 0x45, 0x4c, 0x46]
}

// ─────────────────────────────────────────────────────────────
// Permission check
// ─────────────────────────────────────────────────────────────

pub fn check_exec_permission(path: &str) -> Result<(), ExecError> {
    use crate::kernel::security::AuditEventType;
    use crate::kernel::users::{USER_MANAGER, FilePerm};
    use crate::servers::filesystem::{FileType, FILESYSTEM};

    let info = {
        let fs = FILESYSTEM.lock();
        fs.stat(path)
            .map_err(|_| ExecError::FileNotFound(String::from(path)))?
    };

    let (uid, allowed) = {
        let mgr = USER_MANAGER.lock();
        let uid = mgr.current_euid();
        let file_perm = FilePerm(info.mode);
        let allowed = info.file_type == FileType::Regular
            && !info.locked
            && mgr.can_read_file(info.owner_uid, info.owner_gid, file_perm)
            && mgr.can_execute_file(info.owner_uid, info.owner_gid, file_perm);
        (uid, allowed)
    };

    if allowed {
        Ok(())
    } else {
        crate::kernel::security::SECURITY.write().record_event(
            0,
            uid,
            AuditEventType::PermissionDenied,
            false,
            format!("exec denied: {}", path),
        );
        Err(ExecError::PermissionDenied)
    }
}

/// Exec permission gate for an `exec`/`spawn` initiated BY a specific process.
///
/// Unlike [`check_exec_permission`] (which judges against the global interactive
/// login session — correct for the shell), this checks the file's read+execute
/// bits against the CALLING process's own RBAC identity (its `SecurityContext`
/// euid/egid). The two-identity model otherwise lets a de-escalated or non-session
/// process be judged by whoever holds the session, decoupling the gate from the
/// per-process identity that `register_inherited` carefully assigns. A missing
/// security context resolves to uid/gid 65534 ("nobody") so it fails closed.
pub fn check_exec_permission_for(
    pid: crate::kernel::scheduler::ProcessId,
    path: &str,
) -> Result<(), ExecError> {
    use crate::kernel::security::AuditEventType;
    use crate::kernel::users::FilePerm;
    use crate::servers::filesystem::{FileType, FILESYSTEM};

    let info = {
        let fs = FILESYSTEM.lock();
        fs.stat(path)
            .map_err(|_| ExecError::FileNotFound(String::from(path)))?
    };
    let (euid, egid) = crate::kernel::security::SECURITY
        .read()
        .get_context(pid)
        .map(|c| (c.euid, c.egid))
        .unwrap_or((65534, 65534));
    let perm = FilePerm(info.mode);
    let allowed = info.file_type == FileType::Regular
        && !info.locked
        && perm.check(euid, egid, info.owner_uid, info.owner_gid, true, false, false)
        && perm.check(euid, egid, info.owner_uid, info.owner_gid, false, false, true);
    if allowed {
        Ok(())
    } else {
        crate::kernel::security::SECURITY.write().record_event(
            pid,
            euid,
            AuditEventType::PermissionDenied,
            false,
            format!("exec denied: {}", path),
        );
        Err(ExecError::PermissionDenied)
    }
}

// ─────────────────────────────────────────────────────────────
// Main entry point
// ─────────────────────────────────────────────────────────────

/// Execute a program by path.  Performs permission check, detects type, runs.
pub fn execute_program(path: &str, args: &[String]) -> ExecResult {
    // Permission gate
    if let Err(e) = check_exec_permission(path) {
        return ExecResult::Error(e.message());
    }

    let content = {
        let fs = crate::servers::filesystem::FILESYSTEM.lock();
        match fs.read_file(path) {
            Ok(d)  => d.to_vec(),
            Err(_) => return ExecResult::Error(format!("Cannot read file: {}", path)),
        }
    };

    match detect_program_type(path, &content) {
        ProgramType::Elf         => execute_elf_program(path, &content, args.to_vec()),
        ProgramType::ShellScript => execute_shell_script(&content, args),
        ProgramType::Bytecode    => execute_bytecode(&content, args),
        ProgramType::Unknown     => execute_builtin(path, args),
    }
}

// ─────────────────────────────────────────────────────────────
// ELF execution
// ─────────────────────────────────────────────────────────────

fn execute_elf_program(path: &str, content: &[u8], args: Vec<String>) -> ExecResult {
    match crate::kernel::elf::create_process(path, content, args) {
        Ok(pid) => {
            crate::serial_println!("[exec] ELF '{}' spawned pid={}", path, pid);
            ExecResult::Process(pid)
        }
        Err(e) => ExecResult::Error(format!("ELF load: {}", e.as_str())),
    }
}

// ─────────────────────────────────────────────────────────────
// Shell script execution
// ─────────────────────────────────────────────────────────────

/// Per-script variable store + output buffer.
struct ScriptCtx {
    vars:      BTreeMap<String, String>,
    output:    String,
    exit_code: i32,
}

impl ScriptCtx {
    fn new(args: &[String]) -> Self {
        let mut vars = BTreeMap::new();
        vars.insert(String::from("0"), args.get(0).cloned().unwrap_or_default());
        for (i, a) in args.iter().enumerate() {
            vars.insert(format!("{}", i), a.clone());
        }
        vars.insert(String::from("#"), format!("{}", args.len()));
        ScriptCtx { vars, output: String::new(), exit_code: 0 }
    }

    /// Expand $VAR and ${VAR} in a string.
    fn expand(&self, s: &str) -> String {
        let mut out = String::new();
        let mut chars = s.chars().peekable();
        while let Some(c) = chars.next() {
            if c == '$' {
                if chars.peek() == Some(&'{') {
                    chars.next();
                    let mut name = String::new();
                    for nc in chars.by_ref() {
                        if nc == '}' { break; }
                        name.push(nc);
                    }
                    out.push_str(self.vars.get(&name).map(|s| s.as_str()).unwrap_or(""));
                } else {
                    let mut name = String::new();
                    while chars.peek().map(|c| c.is_alphanumeric() || *c == '_').unwrap_or(false) {
                        name.push(chars.next().unwrap());
                    }
                    if name.is_empty() { out.push('$'); }
                    else { out.push_str(self.vars.get(&name).map(|s| s.as_str()).unwrap_or("")); }
                }
            } else {
                out.push(c);
            }
        }
        out
    }
}

/// Execute a shell script
fn execute_shell_script(content: &[u8], args: &[String]) -> ExecResult {
    let script = match core::str::from_utf8(content) {
        Ok(s)  => s,
        Err(_) => return ExecResult::Error(String::from("Invalid UTF-8 in script")),
    };

    let mut ctx = ScriptCtx::new(args);
    let lines: Vec<&str> = script.lines()
        .skip(if script.starts_with("#!") { 1 } else { 0 })
        .collect();

    for line in &lines {
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') { continue; }

        // Variable assignment: VAR=value
        if let Some(eq) = line.find('=') {
            let lhs = line[..eq].trim();
            if !lhs.is_empty() && lhs.chars().all(|c| c.is_alphanumeric() || c == '_') {
                let rhs = ctx.expand(line[eq+1..].trim().trim_matches('"').trim_matches('\''));
                ctx.vars.insert(String::from(lhs), rhs);
                continue;
            }
        }

        let expanded = ctx.expand(line);
        let parts: Vec<&str> = expanded.split_whitespace().collect();
        if parts.is_empty() { continue; }

        let cmd   = parts[0];
        let cargs: Vec<&str> = parts[1..].to_vec();

        match execute_shell_command(cmd, &cargs) {
            Ok(out) => {
                if !out.is_empty() {
                    ctx.output.push_str(&out);
                    if !out.ends_with('\n') { ctx.output.push('\n'); }
                }
            }
            Err(ref e) if e.starts_with("EXIT:") => {
                ctx.exit_code = e[5..].parse().unwrap_or(0);
                break;
            }
            Err(e) => {
                ctx.output.push_str(&format!("{}: {}\n", cmd, e));
                ctx.exit_code = 1;
            }
        }
    }

    if ctx.exit_code == 0 {
        if ctx.output.is_empty() { ExecResult::Success(0) }
        else                     { ExecResult::Output(ctx.output) }
    } else {
        ExecResult::Error(ctx.output)
    }
}

/// Execute one shell command; Ok(stdout) or Err(message / "EXIT:N").
fn execute_shell_command(cmd: &str, args: &[&str]) -> Result<String, String> {
    use crate::servers::filesystem::FILESYSTEM;
    use core::fmt::Write as _;

    match cmd {
        "echo" => Ok(format!("{}\n", args.join(" "))),
        "printf" => {
            if args.is_empty() { return Ok(String::new()); }
            Ok(args[0].replace("\\n", "\n"))
        }
        "pwd" => {
            let shell = crate::shell::SHELL.lock();
            Ok(format!("{}\n", shell.current_dir))
        }
        "whoami" => {
            let mgr = crate::kernel::users::USER_MANAGER.lock();
            let name = mgr.current_session()
                .map(|s| s.username.clone())
                .unwrap_or_else(|| String::from("nobody"));
            Ok(format!("{}\n", name))
        }
        "hostname" => Ok(String::from("mikro\n")),
        "uname" => {
            if args.contains(&"-a") {
                Ok(String::from("MikroOS mikro 0.1.0 x86_64 GNU/Linux\n"))
            } else {
                Ok(String::from("MikroOS\n"))
            }
        }
        "date" | "uptime" => {
            let secs = crate::kernel::interrupts::uptime_seconds();
            Ok(format!("up {} seconds\n", secs))
        }
        "cat" => {
            if args.is_empty() { return Err(String::from("missing operand")); }
            let path = resolve_script_path(args[0]);
            let fs = FILESYSTEM.lock();
            match fs.read_file(&path) {
                Ok(d) => match core::str::from_utf8(d) {
                    Ok(s)  => Ok(s.to_string()),
                    Err(_) => Err(String::from("binary file")),
                },
                Err(_) => Err(format!("{}: no such file", args[0])),
            }
        }
        "ls" => {
            let path = if args.is_empty() {
                let shell = crate::shell::SHELL.lock();
                shell.current_dir.clone()
            } else {
                resolve_script_path(args[0])
            };
            let fs = FILESYSTEM.lock();
            match fs.read_dir(&path) {
                Ok(entries) => {
                    let names: Vec<&str> = entries.iter().map(|e| e.name.as_str()).collect();
                    Ok(format!("{}\n", names.join("  ")))
                }
                Err(_) => Err(format!("{}: not a directory", path)),
            }
        }
        "mkdir" => {
            if args.is_empty() { return Err(String::from("missing operand")); }
            let path = resolve_script_path(args[0]);
            let mut fs = FILESYSTEM.lock();
            if let Some(idx) = path.rfind('/') {
                let parent = if idx == 0 { "/" } else { &path[..idx] };
                let name   = &path[idx+1..];
                fs.create_dir(parent, name).map(|_| String::new()).map_err(|e| format!("{:?}", e))
            } else {
                Err(String::from("invalid path"))
            }
        }
        "touch" => {
            if args.is_empty() { return Err(String::from("missing operand")); }
            let path = resolve_script_path(args[0]);
            let mut fs = FILESYSTEM.lock();
            if let Some(idx) = path.rfind('/') {
                let parent = if idx == 0 { "/" } else { &path[..idx] };
                let name   = &path[idx+1..];
                fs.create_file(parent, name).map(|_| String::new()).map_err(|e| format!("{:?}", e))
            } else {
                Err(String::from("invalid path"))
            }
        }
        "rm" => {
            if args.is_empty() { return Err(String::from("missing operand")); }
            let path = resolve_script_path(args[0]);
            let mut fs = FILESYSTEM.lock();
            fs.delete(&path).map(|_| String::new()).map_err(|e| format!("{:?}", e))
        }
        "write" | "tee" => {
            if args.len() < 2 { return Err(String::from("usage: write <file> <text>")); }
            let path    = resolve_script_path(args[0]);
            let content = args[1..].join(" ");
            let mut fs  = FILESYSTEM.lock();
            if !fs.exists(&path) {
                if let Some(idx) = path.rfind('/') {
                    let p = if idx == 0 { "/" } else { &path[..idx] };
                    let n = &path[idx+1..];
                    let _ = fs.create_file(p, n);
                }
            }
            fs.write_file(&path, content.as_bytes()).map(|_| String::new()).map_err(|e| format!("{:?}", e))
        }
        "ps" => {
            let sched = crate::kernel::scheduler::SCHEDULER.lock();
            let mut out = String::from("  PID  NAME\n");
            for p in sched.list_processes() {
                let _ = writeln!(out, " {:4}  {}", p.pid, p.name);
            }
            Ok(out)
        }
        "sleep" => Ok(String::new()),
        "true"  => Ok(String::new()),
        "false" => Err(String::from("false")),
        "exit"  => {
            let code: i32 = args.first().and_then(|s| s.parse().ok()).unwrap_or(0);
            Err(format!("EXIT:{}", code))
        }
        _ => Err(String::from("command not found")),
    }
}

fn resolve_script_path(path: &str) -> String {
    if path.starts_with('/') {
        String::from(path)
    } else {
        let shell = crate::shell::SHELL.lock();
        if shell.current_dir == "/" { format!("/{}", path) }
        else                        { format!("{}/{}", shell.current_dir, path) }
    }
}

// ─────────────────────────────────────────────────────────────
// MikroOS Bytecode VM
// ─────────────────────────────────────────────────────────────

const VM_MAX_INSNS: usize = 5_000_000;
const VM_STACK_LIMIT: usize = 4096;
const VM_CALL_LIMIT: usize = 512;

/// Bytecode opcodes
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub enum OpCode {
    Nop = 0x00,
    Halt = 0x01,
    
    // Stack operations
    Push = 0x10,      // Push immediate value
    Pop = 0x11,       // Pop and discard
    Dup = 0x12,       // Duplicate top
    Swap = 0x13,      // Swap top two
    
    // Arithmetic
    Add = 0x20,
    Sub = 0x21,
    Mul = 0x22,
    Div = 0x23,
    Mod = 0x24,
    Neg = 0x25,
    
    // Comparison (push 1 for true, 0 for false)
    Eq = 0x30,
    Ne = 0x31,
    Lt = 0x32,
    Le = 0x33,
    Gt = 0x34,
    Ge = 0x35,
    
    // Logic
    And = 0x40,
    Or = 0x41,
    Not = 0x42,
    
    // Control flow
    Jmp = 0x50,       // Jump to address
    Jz = 0x51,        // Jump if zero
    Jnz = 0x52,       // Jump if not zero
    Call = 0x53,      // Call subroutine
    Ret = 0x54,       // Return
    
    // Memory/Variables
    Load = 0x60,      // Load from variable
    Store = 0x61,     // Store to variable
    
    // I/O and System calls
    Print = 0x70,     // Print top of stack as number
    PrintChar = 0x71, // Print as character
    PrintStr = 0x72,  // Print string literal
    Input = 0x73,     // Read number input
    Println = 0x74,   // Print newline
    
    // String operations
    StrLen = 0x80,
    StrCat = 0x81,
    
    // System
    SysCall = 0xF0,   // System call
    Debug = 0xFF,     // Debug print VM state
}

impl OpCode {
    fn from_u8(val: u8) -> Option<Self> {
        match val {
            0x00 => Some(OpCode::Nop),
            0x01 => Some(OpCode::Halt),
            0x10 => Some(OpCode::Push),
            0x11 => Some(OpCode::Pop),
            0x12 => Some(OpCode::Dup),
            0x13 => Some(OpCode::Swap),
            0x20 => Some(OpCode::Add),
            0x21 => Some(OpCode::Sub),
            0x22 => Some(OpCode::Mul),
            0x23 => Some(OpCode::Div),
            0x24 => Some(OpCode::Mod),
            0x25 => Some(OpCode::Neg),
            0x30 => Some(OpCode::Eq),
            0x31 => Some(OpCode::Ne),
            0x32 => Some(OpCode::Lt),
            0x33 => Some(OpCode::Le),
            0x34 => Some(OpCode::Gt),
            0x35 => Some(OpCode::Ge),
            0x40 => Some(OpCode::And),
            0x41 => Some(OpCode::Or),
            0x42 => Some(OpCode::Not),
            0x50 => Some(OpCode::Jmp),
            0x51 => Some(OpCode::Jz),
            0x52 => Some(OpCode::Jnz),
            0x53 => Some(OpCode::Call),
            0x54 => Some(OpCode::Ret),
            0x60 => Some(OpCode::Load),
            0x61 => Some(OpCode::Store),
            0x70 => Some(OpCode::Print),
            0x71 => Some(OpCode::PrintChar),
            0x72 => Some(OpCode::PrintStr),
            0x73 => Some(OpCode::Input),
            0x74 => Some(OpCode::Println),
            0x80 => Some(OpCode::StrLen),
            0x81 => Some(OpCode::StrCat),
            0xF0 => Some(OpCode::SysCall),
            0xFF => Some(OpCode::Debug),
            _ => None,
        }
    }
}

/// VM State
pub struct VmState {
    pub stack: Vec<i64>,
    pub call_stack: Vec<usize>,
    pub variables: [i64; 256],
    pub pc: usize,
    pub running: bool,
    pub output: String,
}

impl VmState {
    pub fn new() -> Self {
        VmState {
            stack: Vec::with_capacity(256),
            call_stack: Vec::with_capacity(64),
            variables: [0; 256],
            pc: 0,
            running: true,
            output: String::new(),
        }
    }
    
    fn push(&mut self, val: i64) -> Result<(), &'static str> {
        if self.stack.len() >= VM_STACK_LIMIT { return Err("stack overflow"); }
        self.stack.push(val);
        Ok(())
    }
    
    fn pop(&mut self) -> Result<i64, &'static str> {
        self.stack.pop().ok_or("Stack underflow")
    }
    
    fn peek(&self) -> Result<i64, &'static str> {
        self.stack.last().copied().ok_or("Stack empty")
    }
}

/// MKO file header
#[derive(Debug)]
pub struct MkoHeader {
    pub magic: [u8; 4],      // "MKO\0"
    pub version: u8,
    pub flags: u8,
    pub entry_point: u16,    // Offset to start execution
    pub code_size: u32,      // Size of bytecode
    pub data_offset: u32,    // Offset to string data
    pub data_size: u32,      // Size of string data
}

impl MkoHeader {
    pub const SIZE: usize = 20;
    
    pub fn parse(data: &[u8]) -> Option<Self> {
        if data.len() < Self::SIZE {
            return None;
        }
        if data[0..4] != [0x4D, 0x4B, 0x4F, 0x00] {
            return None;
        }
        
        Some(MkoHeader {
            magic: [data[0], data[1], data[2], data[3]],
            version: data[4],
            flags: data[5],
            entry_point: u16::from_le_bytes([data[6], data[7]]),
            code_size: u32::from_le_bytes([data[8], data[9], data[10], data[11]]),
            data_offset: u32::from_le_bytes([data[12], data[13], data[14], data[15]]),
            data_size: u32::from_le_bytes([data[16], data[17], data[18], data[19]]),
        })
    }
}

/// Execute bytecode program
fn execute_bytecode(content: &[u8], args: &[String]) -> ExecResult {
    // Parse header
    let header = match MkoHeader::parse(content) {
        Some(h) => h,
        None => return ExecResult::Error(String::from("Invalid MKO header")),
    };
    
    let code_start = MkoHeader::SIZE;
    let code_end = code_start + header.code_size as usize;
    
    if code_end > content.len() {
        return ExecResult::Error(String::from("Invalid MKO: code section overflow"));
    }
    
    let code = &content[code_start..code_end];
    let data = if header.data_offset > 0 && header.data_size > 0 {
        let data_start = header.data_offset as usize;
        let data_end = data_start + header.data_size as usize;
        if data_end <= content.len() {
            Some(&content[data_start..data_end])
        } else {
            None
        }
    } else {
        None
    };
    
    let mut vm = VmState::new();
    vm.pc = header.entry_point as usize;
    vm.variables[0] = args.len() as i64;
    
    let mut instruction_count = 0usize;
    
    while vm.running {
        if instruction_count >= VM_MAX_INSNS {
            return ExecResult::Error(String::from("Execution limit exceeded (possible infinite loop)"));
        }
        if vm.pc >= code.len() { break; }
        
        let opcode_byte = code[vm.pc];
        let opcode = match OpCode::from_u8(opcode_byte) {
            Some(op) => op,
            None => {
                return ExecResult::Error(format!("Invalid opcode 0x{:02x} at pc={}", opcode_byte, vm.pc));
            }
        };
        
        vm.pc += 1;
        
        match execute_instruction(&mut vm, opcode, code, data) {
            Ok(_) => {}
            Err(e) => return ExecResult::Error(format!("Runtime error at pc={}: {}", vm.pc, e)),
        }
        
        instruction_count += 1;
    }
    
    let exit_code = vm.stack.last().copied().unwrap_or(0) as i32;
    
    if vm.output.is_empty() {
        ExecResult::Success(exit_code)
    } else {
        ExecResult::Output(vm.output)
    }
}

fn execute_instruction(vm: &mut VmState, op: OpCode, code: &[u8], data: Option<&[u8]>) -> Result<(), &'static str> {
    match op {
        OpCode::Nop => {}
        OpCode::Halt => {
            vm.running = false;
        }
        
        // Stack
        OpCode::Push => {
            if vm.pc + 8 > code.len() {
                return Err("Push: out of bounds");
            }
            let val = i64::from_le_bytes([
                code[vm.pc], code[vm.pc+1], code[vm.pc+2], code[vm.pc+3],
                code[vm.pc+4], code[vm.pc+5], code[vm.pc+6], code[vm.pc+7],
            ]);
            vm.pc += 8;
            vm.push(val)?;
        }
        OpCode::Pop => {
            vm.pop()?;
        }
        OpCode::Dup => {
            let val = vm.peek()?;
            vm.push(val)?;
        }
        OpCode::Swap => {
            let a = vm.pop()?;
            let b = vm.pop()?;
            vm.push(a)?;
            vm.push(b)?;
        }
        
        // Arithmetic
        OpCode::Add => {
            let b = vm.pop()?;
            let a = vm.pop()?;
            vm.push(a.wrapping_add(b))?;
        }
        OpCode::Sub => {
            let b = vm.pop()?;
            let a = vm.pop()?;
            vm.push(a.wrapping_sub(b))?;
        }
        OpCode::Mul => {
            let b = vm.pop()?;
            let a = vm.pop()?;
            vm.push(a.wrapping_mul(b))?;
        }
        OpCode::Div => {
            let b = vm.pop()?;
            let a = vm.pop()?;
            if b == 0 {
                return Err("Division by zero");
            }
            vm.push(a / b)?;
        }
        OpCode::Mod => {
            let b = vm.pop()?;
            let a = vm.pop()?;
            if b == 0 {
                return Err("Modulo by zero");
            }
            vm.push(a % b)?;
        }
        OpCode::Neg => {
            let a = vm.pop()?;
            vm.push(-a)?;
        }
        
        // Comparison
        OpCode::Eq => {
            let b = vm.pop()?;
            let a = vm.pop()?;
            vm.push(if a == b { 1 } else { 0 })?;
        }
        OpCode::Ne => {
            let b = vm.pop()?;
            let a = vm.pop()?;
            vm.push(if a != b { 1 } else { 0 })?;
        }
        OpCode::Lt => {
            let b = vm.pop()?;
            let a = vm.pop()?;
            vm.push(if a < b { 1 } else { 0 })?;
        }
        OpCode::Le => {
            let b = vm.pop()?;
            let a = vm.pop()?;
            vm.push(if a <= b { 1 } else { 0 })?;
        }
        OpCode::Gt => {
            let b = vm.pop()?;
            let a = vm.pop()?;
            vm.push(if a > b { 1 } else { 0 })?;
        }
        OpCode::Ge => {
            let b = vm.pop()?;
            let a = vm.pop()?;
            vm.push(if a >= b { 1 } else { 0 })?;
        }
        
        // Logic
        OpCode::And => {
            let b = vm.pop()?;
            let a = vm.pop()?;
            vm.push(if a != 0 && b != 0 { 1 } else { 0 })?;
        }
        OpCode::Or => {
            let b = vm.pop()?;
            let a = vm.pop()?;
            vm.push(if a != 0 || b != 0 { 1 } else { 0 })?;
        }
        OpCode::Not => {
            let a = vm.pop()?;
            vm.push(if a == 0 { 1 } else { 0 })?;
        }
        
        // Control flow
        OpCode::Jmp => {
            if vm.pc + 2 > code.len() {
                return Err("Jmp: out of bounds");
            }
            let addr = u16::from_le_bytes([code[vm.pc], code[vm.pc+1]]) as usize;
            vm.pc = addr;
        }
        OpCode::Jz => {
            if vm.pc + 2 > code.len() {
                return Err("Jz: out of bounds");
            }
            let addr = u16::from_le_bytes([code[vm.pc], code[vm.pc+1]]) as usize;
            vm.pc += 2;
            let val = vm.pop()?;
            if val == 0 {
                vm.pc = addr;
            }
        }
        OpCode::Jnz => {
            if vm.pc + 2 > code.len() {
                return Err("Jnz: out of bounds");
            }
            let addr = u16::from_le_bytes([code[vm.pc], code[vm.pc+1]]) as usize;
            vm.pc += 2;
            let val = vm.pop()?;
            if val != 0 {
                vm.pc = addr;
            }
        }
        OpCode::Call => {
            if vm.pc + 2 > code.len() {
                return Err("Call: out of bounds");
            }
            let addr = u16::from_le_bytes([code[vm.pc], code[vm.pc+1]]) as usize;
            vm.pc += 2;
            if vm.call_stack.len() >= VM_CALL_LIMIT { return Err("call stack overflow"); }
            vm.call_stack.push(vm.pc);
            vm.pc = addr;
        }
        OpCode::Ret => {
            match vm.call_stack.pop() {
                Some(addr) => vm.pc = addr,
                None => vm.running = false,
            }
        }
        
        // Memory
        OpCode::Load => {
            if vm.pc >= code.len() {
                return Err("Load: out of bounds");
            }
            let var = code[vm.pc] as usize;
            vm.pc += 1;
            vm.push(vm.variables[var])?;
        }
        OpCode::Store => {
            if vm.pc >= code.len() {
                return Err("Store: out of bounds");
            }
            let var = code[vm.pc] as usize;
            vm.pc += 1;
            let val = vm.pop()?;
            vm.variables[var] = val;
        }
        
        // I/O
        OpCode::Print => {
            let val = vm.pop()?;
            use core::fmt::Write;
            let _ = write!(vm.output, "{}", val);
        }
        OpCode::PrintChar => {
            let val = vm.pop()?;
            if val >= 0 && val <= 127 {
                vm.output.push(val as u8 as char);
            }
        }
        OpCode::Println => {
            vm.output.push('\n');
        }
        OpCode::PrintStr => {
            // Read string index and length
            if vm.pc + 4 > code.len() {
                return Err("PrintStr: out of bounds");
            }
            let offset = u16::from_le_bytes([code[vm.pc], code[vm.pc+1]]) as usize;
            let len = u16::from_le_bytes([code[vm.pc+2], code[vm.pc+3]]) as usize;
            vm.pc += 4;
            
            if let Some(data) = data {
                if offset + len <= data.len() {
                    if let Ok(s) = core::str::from_utf8(&data[offset..offset+len]) {
                        vm.output.push_str(s);
                    }
                }
            }
        }
        OpCode::Input => {
            vm.push(0)?;
        }
        
        // String operations (stubs)
        OpCode::StrLen => { vm.push(0)?; }
        OpCode::StrCat => {}
        
        // System
        OpCode::SysCall => {
            if vm.pc >= code.len() {
                return Err("SysCall: out of bounds");
            }
            let syscall_num = code[vm.pc];
            vm.pc += 1;
            
            match syscall_num {
                0 => {
                    let c = vm.pop().unwrap_or(0);
                    vm.push(c)?;
                    vm.running = false;
                }
                1 => { vm.output.push('\n'); }
                2 => {
                    let ticks = crate::kernel::interrupts::get_ticks();
                    vm.push(ticks as i64)?;
                }
                3 => { // getpid
                    let pid = crate::kernel::scheduler::SCHEDULER.lock()
                        .current_pid().unwrap_or(0);
                    vm.push(pid as i64)?;
                }
                _ => {}
            }
        }
        OpCode::Debug => {
            use core::fmt::Write;
            let _ = writeln!(vm.output, "[DEBUG] PC={} Stack depth={}", vm.pc, vm.stack.len());
        }
    }
    
    Ok(())
}

// ─────────────────────────────────────────────────────────────
// Built-in fallback
// ─────────────────────────────────────────────────────────────

fn execute_builtin(name: &str, _args: &[String]) -> ExecResult {
    let base = name.rsplit('/').next().unwrap_or(name);
    match base {
        "hello" | "hello.mko" => ExecResult::Output(String::from("Hello, World!\n")),
        "sysinfo" | "sysinfo.sh" => {
            let secs = crate::kernel::interrupts::uptime_seconds();
            let mut out = String::new();
            use core::fmt::Write as _;
            let _ = writeln!(out, "MikroOS 0.1.0 | x86_64 | uptime {}s", secs);
            ExecResult::Output(out)
        }
        _ => ExecResult::Error(format!("{}: not found", name)),
    }
}

// ─────────────────────────────────────────────────────────────
// MKO builder helpers
// ─────────────────────────────────────────────────────────────

fn create_mko(code: &[u8], data: &[u8]) -> Vec<u8> {
    let mut mko = Vec::new();
    mko.extend_from_slice(&[0x4D, 0x4B, 0x4F, 0x00]); // Magic
    mko.push(2); // Version
    mko.push(0); // Flags
    mko.extend_from_slice(&0u16.to_le_bytes()); // Entry point
    mko.extend_from_slice(&(code.len() as u32).to_le_bytes());
    let data_offset = (MkoHeader::SIZE + code.len()) as u32;
    mko.extend_from_slice(&data_offset.to_le_bytes());
    mko.extend_from_slice(&(data.len() as u32).to_le_bytes());
    mko.extend_from_slice(code);
    mko.extend_from_slice(data);
    mko
}

pub fn create_hello_world() -> Vec<u8> {
    let s = b"Hello, World!\n";
    let code = vec![
        OpCode::PrintStr as u8, 0, 0, s.len() as u8, 0,
        OpCode::Halt as u8,
    ];
    create_mko(&code, s)
}

pub fn create_counter() -> Vec<u8> {
    let msg1 = b"Count: ";
    let msg2 = b"\n";
    let code = vec![
        OpCode::Push as u8,  1, 0, 0, 0, 0, 0, 0, 0, OpCode::Store as u8, 1, // var1=1
        // loop @ 11
        OpCode::PrintStr as u8, 0, 0, 7, 0,
        OpCode::Load as u8,  1, OpCode::Print as u8,
        OpCode::PrintStr as u8, 7, 0, 1, 0,
        OpCode::Load as u8,  1, OpCode::Push as u8, 1, 0, 0, 0, 0, 0, 0, 0, OpCode::Add as u8,
        OpCode::Store as u8, 1,
        OpCode::Load as u8,  1, OpCode::Push as u8, 11, 0, 0, 0, 0, 0, 0, 0, OpCode::Lt as u8,
        OpCode::Jnz as u8,   11, 0,
        OpCode::Halt as u8,
    ];
    let mut data = Vec::new();
    data.extend_from_slice(msg1);
    data.extend_from_slice(msg2);
    create_mko(&code, &data)
}

pub fn create_fibonacci() -> Vec<u8> {
    let msg = b"Fib: ";
    let nl  = b"\n";
    let code = vec![
        OpCode::Push as u8,  0,0,0,0,0,0,0,0, OpCode::Store as u8, 1,
        OpCode::Push as u8,  1,0,0,0,0,0,0,0, OpCode::Store as u8, 2,
        OpCode::Push as u8,  0,0,0,0,0,0,0,0, OpCode::Store as u8, 3,
        // loop @ 33
        OpCode::PrintStr as u8, 0,0,5,0,
        OpCode::Load as u8, 1, OpCode::Print as u8,
        OpCode::PrintStr as u8, 5,0,1,0,
        OpCode::Load as u8, 1, OpCode::Load as u8, 2, OpCode::Add as u8, OpCode::Store as u8, 4,
        OpCode::Load as u8, 2, OpCode::Store as u8, 1,
        OpCode::Load as u8, 4, OpCode::Store as u8, 2,
        OpCode::Load as u8, 3, OpCode::Push as u8, 1,0,0,0,0,0,0,0, OpCode::Add as u8,
        OpCode::Store as u8, 3,
        OpCode::Load as u8, 3, OpCode::Push as u8, 12,0,0,0,0,0,0,0, OpCode::Lt as u8,
        OpCode::Jnz as u8, 33,0,
        OpCode::Halt as u8,
    ];
    let mut data = Vec::new();
    data.extend_from_slice(msg);
    data.extend_from_slice(nl);
    create_mko(&code, &data)
}

// ─────────────────────────────────────────────────────────────
// Program installation
// ─────────────────────────────────────────────────────────────

pub fn install_programs() {
    use crate::servers::filesystem::FILESYSTEM;
    let mut fs = FILESYSTEM.lock();

    for dir in &["/System", "/System/Services", "/System/bin", "/Applications", "/Users", "/Library", "/Volumes", "/Developer", "/Recovery", "/tmp", "/var", "/var/log", "/var/run"] {
        let (parent, name) = dir.rsplit_once('/').unwrap_or(("/", dir));
        let parent = if parent.is_empty() { "/" } else { parent };
        let _ = fs.create_dir(parent, name);
    }

    // Seed content for the initrd→fsd pivot: a file placed in the *resident*
    // /Volumes that the kernel hands off to fsd once fsd signals ready (see
    // syscall::fs::sys_fs_ready). After the pivot, /Volumes is served by fsd and
    // this content is read back from its on-disk store.
    let _ = fs.create_file("/Volumes", "SEED.txt");
    let _ = fs.write_file("/Volumes/SEED.txt", b"seeded from the boot-fs, pivoted to fsd");

    // Ring-3 ELF user programs generated by build.rs from userspace/bin.
    for program in EMBEDDED_USER_PROGRAMS {
        install_user_program(&mut fs, program.install_path, program.bytes);
    }

    // GUI assets (fonts, wallpaper, icon/cursor SVGs) → /etc/system/assets, loaded
    // at runtime by the compositor/greeter/apps instead of baked into each binary.
    for (path, bytes) in EMBEDDED_ASSETS {
        install_data_file(&mut fs, path, bytes);
    }

    // MKO binaries
    macro_rules! mko {
        ($name:expr, $data:expr) => {{
            let data = $data;
            let _ = fs.create_file("/System/bin", $name);
            let _ = fs.write_file(&format!("/System/bin/{}", $name), &data);
            let _ = fs.set_mode(&format!("/System/bin/{}", $name), 0o755);
        }};
    }
    mko!("hello.mko",   create_hello_world());
    mko!("counter.mko", create_counter());
    mko!("fib.mko",     create_fibonacci());

    // Shell scripts
    macro_rules! sh {
        ($name:expr, $bytes:expr) => {{
            let _ = fs.create_file("/System/bin", $name);
            let _ = fs.write_file(&format!("/System/bin/{}", $name), $bytes as &[u8]);
            let _ = fs.set_mode(&format!("/System/bin/{}", $name), 0o755);
        }};
    }

    sh!("demo.sh", b"#!/bin/sh\n\
echo ============================================\n\
echo  MikroOS Demo\n\
echo ============================================\n\
echo\n\
echo [1] Identity:\n\
whoami\n\
hostname\n\
uname -a\n\
echo\n\
echo [2] Uptime:\n\
uptime\n\
echo\n\
echo [3] /bin contents:\n\
ls /bin\n\
echo\n\
echo [4] Process list:\n\
ps\n\
echo\n\
echo Demo complete!\n\
exit 0\n");

    sh!("bg_worker.sh", b"#!/bin/sh\n\
echo [bg_worker] starting\n\
echo [bg_worker] tick 1\n\
echo [bg_worker] tick 2\n\
echo [bg_worker] tick 3\n\
echo [bg_worker] done\n\
exit 0\n");

    sh!("sysinfo.sh", b"#!/bin/sh\n\
echo MikroOS System Information\n\
echo ==========================\n\
uname -a\n\
uptime\n\
whoami\n\
ls /bin\n");

    crate::serial_println!(
        "[executor] installed {} ELF programs plus scripts/MKO to /bin",
        EMBEDDED_USER_PROGRAMS.len()
    );
}

fn install_user_program(
    fs: &mut crate::servers::filesystem::VirtualFilesystem,
    full_path: &str,
    bytes: &[u8],
) {
    let (parent, name) = full_path.rsplit_once('/').unwrap_or(("/", full_path));
    let parent = if parent.is_empty() { "/" } else { parent };
    let _ = fs.create_dir_all(parent);
    if !fs.exists(full_path) {
        let _ = fs.create_file(parent, name);
    } else {
        // A stale copy hydrated from the persistent disk may carry a locked or
        // read-only attribute that would make the overwrite below fail. The
        // embedded build is canonical for these paths — exec_sig verifies the
        // on-VFS bytes against the *current* kernel's manifest, so a stale
        // binary surviving here is blocked at spawn ("[sig] BLOCK Mismatch").
        let _ = fs.unlock_file(full_path);
        let _ = fs.set_mode(full_path, 0o755);
    }
    if let Err(e) = fs.write_file(full_path, bytes) {
        crate::serial_println!("[executor] install FAILED for {}: {:?}", full_path, e);
    }
    let _ = fs.set_mode(full_path, 0o755);
}

/// Install a non-executable data file (e.g. a GUI asset) into the VFS, creating
/// any missing parent directories. Like `install_user_program` but mode 0o644.
fn install_data_file(
    fs: &mut crate::servers::filesystem::VirtualFilesystem,
    full_path: &str,
    bytes: &[u8],
) {
    let (parent, name) = full_path.rsplit_once('/').unwrap_or(("/", full_path));
    let parent = if parent.is_empty() { "/" } else { parent };
    let _ = fs.create_dir_all(parent);
    if !fs.exists(full_path) {
        let _ = fs.create_file(parent, name);
    }
    let _ = fs.write_file(full_path, bytes);
    let _ = fs.set_mode(full_path, 0o644);
}

/// Launch the first user-space process.  This must run before any other Ring-3
/// process is created so `/init` becomes PID 1 and owns orphan reparenting.
pub fn launch_init_process() -> Option<u64> {
    // `init=` from the boot configuration (kernel::bootcfg); falls back to
    // /init if the override is missing or not an ELF.
    let wanted = crate::kernel::bootcfg::init_path();
    let read = |path: &str| -> Option<Vec<u8>> {
        let fs = crate::servers::filesystem::FILESYSTEM.lock();
        match fs.read_file(path) {
            Ok(bytes) if crate::kernel::elf::is_elf(bytes) => Some(bytes.to_vec()),
            Ok(_) => {
                crate::serial_println!("[init] {} is not a valid ELF image", path);
                None
            }
            Err(e) => {
                crate::serial_println!("[init] cannot read {}: {:?}", path, e);
                None
            }
        }
    };
    let (path, data) = match read(&wanted) {
        Some(d) => (wanted, d),
        None if wanted != "/init" => {
            crate::serial_println!("[init] boot config init={} unusable; falling back to /init", wanted);
            (alloc::string::String::from("/init"), read("/init")?)
        }
        None => return None,
    };

    x86_64::instructions::interrupts::without_interrupts(|| {
        match crate::kernel::elf::create_process(&path, &data, Vec::new()) {
            Ok(pid) => {
                crate::kernel::syscall::set_process_cwd(pid, "/");
                crate::serial_println!("[init] launched {} as pid={}", path, pid);
                Some(pid)
            }
            Err(e) => {
                crate::serial_println!("[init] failed to launch {}: {}", path, e.as_str());
                None
            }
        }
    })
}
