//! Shell service-management commands.

use alloc::string::String;
use alloc::vec::Vec;

use crate::console::{print_error, print_success};
use crate::println;

pub fn cmd_service(args: &[&str]) {
    use crate::kernel::serviced::SERVICE_DAEMON;

    SERVICE_DAEMON.lock().process_pending_restarts();

    if args.is_empty() {
        println!("Usage: service <action> [name]");
        println!();
        println!("Actions:");
        println!("  list              - list all services");
        println!("  status [name]     - show service status");
        println!("  start  <name>     - start a service");
        println!("  stop   <name>     - stop a service");
        println!("  restart <name>    - restart a service");
        println!("  enable  <name>    - enable autostart");
        println!("  disable <name>    - disable autostart");
        println!("  register <name> <path> [--auto] - register ELF service");
        return;
    }

    let action = args[0];

    match action {
        "list" | "ls" => {
            let sd = SERVICE_DAEMON.lock();
            let svcs = sd.list();
            if svcs.is_empty() {
                println!("No services registered.");
                return;
            }
            println!();
            println!(" Name              State    Auto  PID    Description");
            println!(" ----------------  -------  ----  -----  -------------------------------");
            let mut sorted: Vec<_> = svcs.into_iter().collect();
            sorted.sort_by(|a, b| a.name.cmp(&b.name));
            for s in sorted {
                println!(
                    " {:16}  {:7}  {:4}  {:>5}  {}",
                    s.name,
                    s.state.as_str(),
                    if s.autostart { "yes" } else { "no" },
                    s.pid.map(|p| alloc::format!("{}", p)).unwrap_or_else(|| String::from("-")),
                    s.description,
                );
            }
            println!();
        }
        "status" => {
            if args.len() < 2 {
                cmd_service(&["list"]);
                return;
            }
            let name = args[1];
            let sd = SERVICE_DAEMON.lock();
            match sd.get(name) {
                Some(s) => {
                    println!();
                    println!(" Service  : {}", s.name);
                    println!(" State    : {}", s.state.as_str());
                    println!(" PID      : {}", s.pid.map(|p| alloc::format!("{}", p)).unwrap_or_else(|| String::from("none")));
                    println!(" Autostart: {}", if s.autostart { "yes" } else { "no" });
                    println!(" Type     : {:?}", s.kind);
                    println!(" Restarts : {}", s.restart_count);
                    println!(" Restart : {} (limit {})", s.restart_policy.as_str(), s.restart_limit);
                    println!(" Last exit: {}", s.last_exit_code.map(|c| alloc::format!("{}", c)).unwrap_or_else(|| String::from("none")));
                    println!(" Desc     : {}", s.description);
                    if let Some(ref p) = s.exec_path {
                        println!(" Path     : {}", p);
                    }
                    if !s.log.is_empty() {
                        println!(" Log:");
                        let start = s.log.len().saturating_sub(5);
                        for entry in &s.log[start..] {
                            println!("   {}", entry);
                        }
                    }
                    println!();
                }
                None => print_error(&alloc::format!("Service '{}' not found", name)),
            }
        }
        "start" => {
            if args.len() < 2 {
                println!("Usage: service start <name>");
                return;
            }
            let name = args[1];
            match SERVICE_DAEMON.lock().start(name) {
                Ok(pid) => print_success(&alloc::format!("Service '{}' started (pid={})", name, pid)),
                Err(e) => print_error(&e),
            }
        }
        "stop" => {
            if args.len() < 2 {
                println!("Usage: service stop <name>");
                return;
            }
            let name = args[1];
            match SERVICE_DAEMON.lock().stop(name) {
                Ok(()) => print_success(&alloc::format!("Service '{}' stopped", name)),
                Err(e) => print_error(&e),
            }
        }
        "restart" => {
            if args.len() < 2 {
                println!("Usage: service restart <name>");
                return;
            }
            let name = args[1];
            match SERVICE_DAEMON.lock().restart(name) {
                Ok(pid) => print_success(&alloc::format!("Service '{}' restarted (pid={})", name, pid)),
                Err(e) => print_error(&e),
            }
        }
        "enable" => {
            if args.len() < 2 {
                println!("Usage: service enable <name>");
                return;
            }
            match SERVICE_DAEMON.lock().enable(args[1]) {
                Ok(()) => print_success(&alloc::format!("Service '{}' enabled", args[1])),
                Err(e) => print_error(&e),
            }
        }
        "disable" => {
            if args.len() < 2 {
                println!("Usage: service disable <name>");
                return;
            }
            match SERVICE_DAEMON.lock().disable(args[1]) {
                Ok(()) => print_success(&alloc::format!("Service '{}' disabled", args[1])),
                Err(e) => print_error(&e),
            }
        }
        "register" => {
            if args.len() < 3 {
                println!("Usage: service register <name> <elf_path> [--auto]");
                return;
            }
            let name = args[1];
            let path = args[2];
            let auto = args.contains(&"--auto");
            SERVICE_DAEMON.lock().register_executable(
                name,
                "User-registered service",
                path,
                auto,
            );
            print_success(&alloc::format!("Service '{}' registered (path={})", name, path));
        }
        _ => print_error(&alloc::format!("Unknown service action: '{}'", action)),
    }
}
