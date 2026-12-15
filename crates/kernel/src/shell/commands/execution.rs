use super::*;

/// Execute a program — auto-detects format, supports background (`&`).
pub(super) fn cmd_exec(args: &[&str]) {
    if args.is_empty() {
        println!("Usage: exec <file> [args...] [&]");
        println!();
        println!("Supported formats (auto-detected):");
        println!("  ELF binary   - native executable");
        println!("  .sh / #!     - shell script");
        println!("  .mko         - MikroOS bytecode");
        println!();
        println!("Options:");
        println!("  &           - run in background (returns immediately)");
        println!("  --ring3     - enter Ring 3 (ELF only)");
        println!();
        println!("Examples:");
        println!("  exec /System/bin/hello");
        println!("  exec /System/bin/hello &");
        println!("  exec /System/bin/app --ring3");
        return;
    }

    let background = args.last().map(|&a| a == "&").unwrap_or(false);
    let args_trimmed: &[&str] = if background { &args[..args.len()-1] } else { args };

    let path = args_trimmed[0];
    let exec_args: Vec<String> = args_trimmed[1..].iter().map(|s| String::from(*s)).collect();
    execute_program_entry(path, exec_args, background);
}


// ============================================================
// Background job commands
// ============================================================


pub(super) fn cmd_jobs() {
    use crate::kernel::serviced::JOB_TABLE;
    let mut jt = JOB_TABLE.lock();
    // Drain Done (Stopped) jobs — displayed once then removed, matching bash behaviour.
    let done = jt.take_done();
    // Whatever remains is still running.
    let running: alloc::vec::Vec<_> = jt.list().to_vec();

    if running.is_empty() && done.is_empty() {
        println!("No background jobs.");
        return;
    }
    println!();
    println!(" Job  PID    Status   Command");
    println!(" ───  ─────  ───────  ────────────────────────────────");
    for j in &running {
        println!(" [{:>2}] {:>5}  Running  {}", j.job_id, j.pid, j.name);
    }
    for j in &done {
        println!(" [{:>2}] {:>5}  Done     {}", j.job_id, j.pid, j.name);
    }
    println!();
}


pub(super) fn cmd_fg(args: &[&str]) {
    if args.is_empty() {
        println!("Usage: fg <job_id>");
        return;
    }
    match args[0].parse::<usize>() {
        Ok(id) => {
            let jt = crate::kernel::serviced::JOB_TABLE.lock();
            if let Some(j) = jt.list().iter().find(|j| j.job_id == id) {
                print_info(&alloc::format!("Job [{}] pid={} '{}'", j.job_id, j.pid, j.name));
                print_info("(foreground wait not yet implemented — use 'ps' to monitor)");
            } else {
                print_error(&alloc::format!("No such job: {}", id));
            }
        }
        Err(_) => print_error("Invalid job id"),
    }
}


pub(super) fn cmd_bg(args: &[&str]) {
    if args.is_empty() {
        println!("Usage: bg <job_id>");
        return;
    }
    match args[0].parse::<usize>() {
        Ok(id) => {
            let jt = crate::kernel::serviced::JOB_TABLE.lock();
            if let Some(j) = jt.list().iter().find(|j| j.job_id == id) {
                print_info(&alloc::format!("Job [{}] pid={} running in background", j.job_id, j.pid));
            } else {
                print_error(&alloc::format!("No such job: {}", id));
            }
        }
        Err(_) => print_error("Invalid job id"),
    }
}

// ============================================================
// ============================================================
// sudo command
// ============================================================


