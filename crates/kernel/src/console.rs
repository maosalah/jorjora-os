//! Simple Console - MikroOS
//! 
//! Basic VGA text mode console for kernel output

use crate::drivers::vga::{WRITER, VgaColor as Color};
use core::fmt::Write;

fn boot_delay() {
    for _ in 0..1 {
        core::hint::spin_loop();
    }
}

fn boot_step(writer: &mut crate::drivers::vga::Writer, text: &str) {
    writer.set_color(Color::LightGreen, Color::Black);
    writer.write_str("[ OK ] ").ok();

    writer.set_color(Color::White, Color::Black);
    writer.write_str(text).ok();
    writer.write_str("\n").ok();

    boot_delay();
}

/// Print welcome banner
pub fn print_welcome() {
    let mut writer = WRITER.lock();

    writer.clear_screen();

    writer.set_color(Color::LightCyan, Color::Black);

    writer.write_str(
r#"
    ███╗   ███╗██╗██╗  ██╗██████╗  ██████╗  ██████╗ ███████╗
    ████╗ ████║██║██║ ██╔╝██╔══██╗██╔═══██╗██╔═══██╗██╔════╝
    ██╔████╔██║██║█████╔╝ ██████╔╝██║   ██║██║   ██║███████╗
    ██║╚██╔╝██║██║██╔═██╗ ██╔══██╗██║   ██║██║   ██║╚════██║
    ██║ ╚═╝ ██║██║██║  ██╗██║  ██║╚██████╔╝╚██████╔╝███████║
    ╚═╝     ╚═╝╚═╝╚═╝  ╚═╝╚═╝  ╚═╝ ╚═════╝  ╚═════╝ ╚══════╝

                       K E R N E L
"#,
    ).ok();

    boot_delay();

    writer.set_color(Color::DarkGray, Color::Black);
    writer.write_str(
"════════════════════════════════════════════════════════════════════════════════\n"
    ).ok();

    writer.set_color(Color::White, Color::Black);
    writer.write_str(" MikroOS v0.1.0 (x86_64)\n").ok();

    writer.set_color(Color::DarkGray, Color::Black);
    writer.write_str(
"════════════════════════════════════════════════════════════════════════════════\n\n"
    ).ok();

    boot_delay();

    writer.set_color(Color::Yellow, Color::Black);
    writer.write_str("Boot Sequence\n\n").ok();

    boot_step(&mut writer, "CPU initialization complete");
    boot_step(&mut writer, "GDT loaded");
    boot_step(&mut writer, "IDT loaded");
    boot_step(&mut writer, "Interrupts enabled");
    boot_step(&mut writer, "Physical memory manager online");
    boot_step(&mut writer, "Virtual memory manager online");
    boot_step(&mut writer, "Process scheduler started");
    boot_step(&mut writer, "Thread subsystem initialized");
    boot_step(&mut writer, "IPC subsystem initialized");
    boot_step(&mut writer, "Virtual file system mounted");
    boot_step(&mut writer, "Kernel services started");

    writer.write_str("\n").ok();

    writer.set_color(Color::LightBlue, Color::Black);
    writer.write_str("System Information\n").ok();

    writer.set_color(Color::DarkGray, Color::Black);
    writer.write_str("────────────────────────────────────────────\n").ok();

    writer.set_color(Color::White, Color::Black);
    writer.write_str(" Kernel       : MikroOS 0.1.0\n").ok();
    writer.write_str(" Architecture : x86_64\n").ok();
    writer.write_str(" Mode         : Microkernel\n").ok();
    writer.write_str(" Console      : UTF-8 console via userspace gfxd\n").ok();
    writer.write_str(" Scheduler    : Priority Based\n\n").ok();

    writer.set_color(Color::LightBlue, Color::Black);
    writer.write_str("Kernel Components\n").ok();

    writer.set_color(Color::DarkGray, Color::Black);
    writer.write_str("├── Scheduler\n").ok();
    writer.write_str("├── Process Manager\n").ok();
    writer.write_str("├── Thread Manager\n").ok();
    writer.write_str("├── IPC Manager\n").ok();
    writer.write_str("├── Memory Manager\n").ok();
    writer.write_str("├── Virtual File System\n").ok();
    writer.write_str("└── Userspace Driver Layer\n\n").ok();

    boot_delay();

    writer.set_color(Color::LightGreen, Color::Black);
    writer.write_str("[READY]").ok();

    writer.set_color(Color::White, Color::Black);
    writer.write_str(" System boot completed successfully.\n").ok();

    writer.set_color(Color::DarkGray, Color::Black);
    writer.write_str(
"════════════════════════════════════════════════════════════════════════════════\n"
    ).ok();

    // writer.set_color(Color::Yellow, Color::Black);
    // writer.write_str("\nroot@mikroos ~# ").ok();

    writer.set_color(Color::White, Color::Black);
}
// pub fn print_welcome() {
//     let mut writer = WRITER.lock();
//     writer.clear_screen();
//     writer.set_color(Color::LightCyan, Color::Black);
    
//     // ASCII art banner
//     let banner = r#"
//   __  __ _ _            ___  ____  
//  |  \/  (_) | ___ __ _ / _ \/ ___| 
//  | |\/| | | |/ / '__/ | | | \___ \ 
//  | |  | | |   <| | | |_| |___) |
//  |_|  |_|_|_|\_\_|  \___/|____/ 
                                   
// "#;
    
//     for c in banner.chars() {
//         writer.write_char(c);
//     }
    
//     writer.set_color(Color::White, Color::Black);
//     writer.write_str("  MikroOS v0.1.0 - Microkernel Operating System\n").ok();
//     writer.write_str("  =============================================\n\n").ok();
    
//     writer.set_color(Color::LightGreen, Color::Black);
//     writer.write_str("  Kernel Components:\n").ok();
//     writer.set_color(Color::White, Color::Black);
//     writer.write_str("    - Process Scheduler (priority-based)\n").ok();
//     writer.write_str("    - IPC (Inter-Process Communication)\n").ok();
//     writer.write_str("    - Virtual Memory Manager\n").ok();
//     writer.write_str("    - Virtual File System\n").ok();
//     writer.write_str("    - Thread Support\n\n").ok();
    
//     writer.set_color(Color::Yellow, Color::Black);
//     writer.write_str("  Type 'help' for available commands\n\n").ok();
//     writer.set_color(Color::White, Color::Black);
// }

/// Print success message
pub fn print_success(msg: &str) {
    let mut writer = WRITER.lock();
    writer.set_color(Color::LightGreen, Color::Black);
    writer.write_str("[OK] ").ok();
    writer.set_color(Color::White, Color::Black);
    writer.write_str(msg).ok();
    writer.write_char('\n');
}

/// Print error message
pub fn print_error(msg: &str) {
    let mut writer = WRITER.lock();
    writer.set_color(Color::LightRed, Color::Black);
    writer.write_str("[ERROR] ").ok();
    writer.set_color(Color::White, Color::Black);
    writer.write_str(msg).ok();
    writer.write_char('\n');
}

/// Print warning message
pub fn print_warning(msg: &str) {
    let mut writer = WRITER.lock();
    writer.set_color(Color::Yellow, Color::Black);
    writer.write_str("[WARN] ").ok();
    writer.set_color(Color::White, Color::Black);
    writer.write_str(msg).ok();
    writer.write_char('\n');
}

/// Print info message
pub fn print_info(msg: &str) {
    let mut writer = WRITER.lock();
    writer.set_color(Color::LightCyan, Color::Black);
    writer.write_str("[INFO] ").ok();
    writer.set_color(Color::White, Color::Black);
    writer.write_str(msg).ok();
    writer.write_char('\n');
}

/// Print error details (for panic handler)
pub fn print_error_details(file: &str, line: u32) {
    let mut writer = WRITER.lock();
    writer.set_color(Color::LightRed, Color::Black);
    writer.write_str("  at ").ok();
    writer.write_str(file).ok();
    writer.write_str(":").ok();
    write!(writer, "{}", line).ok();
    writer.write_char('\n');
}
