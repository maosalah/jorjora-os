use super::*;

/// Help command
pub(super) fn cmd_help() {
    println!();
    println!("┌──────────────────────────────────────────────────────────┐");
    println!("│                    MikroOS Commands                      │");
    println!("├──────────────────────────────────────────────────────────┤");
    
    for (cmd, desc) in COMMANDS {
        println!("│  {:12} - {:40}│", cmd, desc);
    }
    
    println!("└──────────────────────────────────────────────────────────┘");
}


/// Clear screen
pub(super) fn cmd_clear() {
    WRITER.lock().clear_screen();
}


/// Memory information
pub(super) fn cmd_memory() {
    println!();
    println!("┌──────────────────────────────────┐");
    println!("│        Memory Information        │");
    println!("├──────────────────────────────────┤");
    println!("│  Heap Start: 0x{:016X}│", HEAP_START);
    println!("│  Heap Size:  {:6} KB           │", HEAP_SIZE / 1024);
    println!("│  Page Size:  4 KB                │");
    println!("├──────────────────────────────────┤");
    
    // Show memory usage estimate
    let scheduler = SCHEDULER.lock();
    let process_count = scheduler.list_processes().len();
    drop(scheduler);
    
    println!("│  Active Processes: {:3}           │", process_count);
    println!("└──────────────────────────────────┘");
    print_success("Memory subsystem operational");
}


/// Spawn new process
pub(super) fn cmd_spawn(args: &[&str]) {
    let name = args.first().unwrap_or(&"unnamed");
    let priority = if args.len() > 1 {
        match args[1].to_lowercase().as_str() {
            "low" => Priority::Low,
            "high" => Priority::High,
            "critical" => Priority::Critical,
            _ => Priority::Normal,
        }
    } else {
        Priority::Normal
    };
    
    let pid = crate::kernel::scheduler::spawn(name, priority);
    print_success(&format!("Process '{}' created with PID {}", name, pid));
}


/// List threads
pub(super) fn cmd_threads() {
    use crate::kernel::thread::THREAD_MANAGER;
    
    println!();
    println!("┌──────────────────────────────────────────────────────────┐");
    println!("│                     Thread List                          │");
    println!("├──────────────────────────────────────────────────────────┤");
    println!("│  TID   | PID   | Name             | State      | Main    │");
    println!("├──────────────────────────────────────────────────────────┤");
    
    let manager = THREAD_MANAGER.lock();
    for thread in manager.list_threads() {
        if thread.state == crate::kernel::thread::ThreadState::Terminated {
            continue;
        }
        let state = match thread.state {
            crate::kernel::thread::ThreadState::Ready => "Ready     ",
            crate::kernel::thread::ThreadState::Running => "Running   ",
            crate::kernel::thread::ThreadState::Blocked => "Blocked   ",
            crate::kernel::thread::ThreadState::Terminated => "Term      ",
        };
        let main_str = if thread.is_main { "Yes" } else { "No " };
        println!("│  {:5} | {:5} | {:16} | {} | {:8}│", 
            thread.tid, thread.pid, thread.name, state, main_str);
    }
    println!("└──────────────────────────────────────────────────────────┘");
    println!("│  Total active threads: {:3}                              │", manager.thread_count());
    println!("└──────────────────────────────────────────────────────────┘");
}


// ===== Text Editor =====


/// IPC channel information
pub(super) fn cmd_ipc() {
    use crate::kernel::ipc;
    
    println!();
    println!("┌──────────────────────────────────┐");
    println!("│         IPC Channel Status       │");
    println!("├──────────────────────────────────┤");
    println!("│  Active Channels: {:10}    │", ipc::channel_count());
    println!("│  Messages Queued: {:10}    │", ipc::total_messages());
    println!("└──────────────────────────────────┘");
    
    print_info("IPC subsystem operational");
}


/// Change color
pub(super) fn cmd_color(args: &[&str]) {
    if args.is_empty() {
        println!();
        println!("Usage: color <name>");
        println!("Available: white green cyan red yellow blue magenta");
        return;
    }
    
    let color = match args[0].to_lowercase().as_str() {
        "white" => Color::White,
        "green" => Color::LightGreen,
        "cyan" => Color::LightCyan,
        "red" => Color::LightRed,
        "yellow" => Color::Yellow,
        "blue" => Color::LightBlue,
        "magenta" => Color::Magenta,
        "pink" => Color::Pink,
        _ => {
            print_error("Unknown color");
            return;
        }
    };
    
    WRITER.lock().set_color(color, Color::Black);
    print_success("Color changed");
}


/// Run tests
pub(super) fn cmd_test() {
    println!();
    println!("Running system tests...");
    println!();
    
    // Memory test
    print!("  Memory allocation... ");
    let test_vec: Vec<u32> = (0..100).collect();
    if test_vec.len() == 100 {
        print_success("PASS");
    } else {
        print_error("FAIL");
    }
    
    // IPC test
    print!("  IPC channel... ");
    let channel_id = crate::kernel::ipc::create_channel();
    if channel_id > 0 {
        print_success("PASS");
    } else {
        print_error("FAIL");
    }
    
    // Scheduler test
    print!("  Scheduler... ");
    let pid = crate::kernel::scheduler::spawn("test_proc", Priority::Normal);
    if pid > 0 {
        crate::kernel::scheduler::terminate_process(pid);
        print_success("PASS");
    } else {
        print_error("FAIL");
    }
    
    // Filesystem test
    print!("  Filesystem read... ");
    let fs = crate::servers::filesystem::FILESYSTEM.lock();
    if fs.read_dir("/").is_ok() {
        drop(fs);
        print_success("PASS");
    } else {
        drop(fs);
        print_error("FAIL");
    }
    
    // File create/write/read test
    print!("  File operations... ");
    {
        let mut fs = crate::servers::filesystem::FILESYSTEM.lock();
        let _ = fs.create_file("/tmp", "test.txt");
        let _ = fs.write_file("/tmp/test.txt", b"Hello MikroOS!");
        let read_ok = fs.read_file("/tmp/test.txt")
            .map(|c| c == b"Hello MikroOS!")
            .unwrap_or(false);
        let _ = fs.delete("/tmp/test.txt");
        if read_ok {
            print_success("PASS");
        } else {
            print_error("FAIL");
        }
    }
    
    // Disk detection test
    print!("  Disk detection... ");
    {
        let fs = crate::servers::filesystem::FILESYSTEM.lock();
        let disks = fs.list_disks();
        if disks.len() >= 2 {
            print_success("PASS");
        } else {
            print_error("FAIL");
        }
    }
    
    // Mount/unmount test
    print!("  Mount operations... ");
    {
        let mut fs = crate::servers::filesystem::FILESYSTEM.lock();
        let mount_ok = fs.mount("/dev/hda", "/mnt/disk1", "mikro", false).is_ok();
        let unmount_ok = fs.unmount("/mnt/disk1").is_ok();
        if mount_ok && unmount_ok {
            print_success("PASS");
        } else {
            print_error("FAIL");
        }
    }
    
    // Copy/rename test
    print!("  Copy/rename ops... ");
    {
        let mut fs = crate::servers::filesystem::FILESYSTEM.lock();
        let _ = fs.create_file("/tmp", "src.txt");
        let _ = fs.write_file("/tmp/src.txt", b"test content");
        let copy_ok = fs.copy("/tmp/src.txt", "/tmp/dst.txt").is_ok();
        let rename_ok = fs.rename("/tmp/dst.txt", "/tmp/renamed.txt").is_ok();
        let _ = fs.delete("/tmp/src.txt");
        let _ = fs.delete("/tmp/renamed.txt");
        if copy_ok && rename_ok {
            print_success("PASS");
        } else {
            print_error("FAIL");
        }
    }
    
    println!();
    print_success("All tests completed");
}


/// Reboot system: sync filesystems, then FADT reset register → 8042 → triple
/// fault (kernel::power). Root only.
pub(super) fn cmd_reboot() {
    if !super::require_root() {
        return;
    }
    println!();
    print_warning("Syncing filesystems and rebooting...");
    crate::kernel::power::reboot();
}


/// Halt / shut down: sync filesystems, then ACPI S5 power-off with emulator
/// fallbacks (kernel::power). Root only.
pub(super) fn cmd_halt() {
    if !super::require_root() {
        return;
    }
    println!();
    print_warning("Syncing filesystems and powering off...");
    println!("Goodbye!");
    crate::kernel::power::poweroff();
}

// ============================================================
// Network Commands
// ============================================================


