use super::*;

/// List block devices (disks and partitions) from the block-device registry.
pub(super) fn cmd_disks() {
    use crate::drivers::blockdev::{self, DevKind};
    let devs = blockdev::devices();
    let mounts: alloc::vec::Vec<(String, String)> = {
        let fs = crate::servers::filesystem::FILESYSTEM.lock();
        fs.list_mounts().iter().map(|m| (m.device.clone(), m.mount_point.clone())).collect()
    };
    if devs.is_empty() {
        println!("No block devices found.");
        return;
    }
    println!("{:<12} {:>10}  {:<4} {:<44} {}", "DEVICE", "SIZE", "TYPE", "MODEL / PARTITION", "MOUNTED ON");
    for d in &devs {
        let bytes = d.sector_count() * d.sector_size() as u64;
        let size = if bytes >= 10 * 1024 * 1024 * 1024 {
            alloc::format!("{} GiB", bytes >> 30)
        } else if bytes >= 10 * 1024 * 1024 {
            alloc::format!("{} MiB", bytes >> 20)
        } else {
            alloc::format!("{} KiB", bytes >> 10)
        };
        let kind = if d.kind() == DevKind::Disk { "disk" } else { "part" };
        let desc = match d.partition_info() {
            Some((parent, start, _)) => alloc::format!("{} @{} on {}", d.model(), start, parent),
            None => String::from(d.model()),
        };
        let path = alloc::format!("/dev/{}", d.name());
        let mp = mounts.iter().find(|(dev, _)| *dev == path).map(|(_, m)| m.as_str()).unwrap_or("");
        let name = if d.kind() == DevKind::Disk { String::from(d.name()) } else { alloc::format!("  {}", d.name()) };
        println!("{:<12} {:>10}  {:<4} {:<44} {}", name, size, kind, desc.chars().take(44).collect::<String>(), mp);
    }
}


/// Mount a FAT volume: `mount <device> [mount_point]` (default /Volumes/<label>).
pub(super) fn cmd_mount(args: &[&str]) {
    use crate::servers::filesystem::FILESYSTEM;
    if args.is_empty() {
        // No arguments: list the mounts, like Unix mount(8).
        let fs = FILESYSTEM.lock();
        for m in fs.list_mounts() {
            println!("{} on {} type {} ({})", m.device, m.mount_point, m.fs_type, if m.readonly { "ro" } else { "rw" });
        }
        return;
    }
    if !require_root() { return; }
    let device = args[0];
    let mount_point = args.get(1).copied().unwrap_or("");
    let fs_type = args.get(2).copied().unwrap_or("auto");
    let mut fs = FILESYSTEM.lock();
    match fs.mount(device, mount_point, fs_type, true) {
        Ok(_) => {
            let mp = fs.mount_point_of(device).unwrap_or_default();
            print_success(&format!("Mounted '{}' at '{}' (read-only)", device, mp));
        }
        Err(e) => {
            let why = match e {
                crate::servers::filesystem::FsError::DeviceNotFound => "no such device (see `disks`)",
                crate::servers::filesystem::FsError::IoError => "not a FAT volume, or read error",
                crate::servers::filesystem::FsError::DeviceBusy => "device already mounted",
                crate::servers::filesystem::FsError::AlreadyMounted => "mount point in use",
                crate::servers::filesystem::FsError::DirectoryNotEmpty => "mount point not empty",
                crate::servers::filesystem::FsError::NotFound => "mount point missing (only /Volumes/* and /mnt/* are auto-created)",
                _ => "failed",
            };
            print_error(&format!("Cannot mount {}: {} ({:?})", device, why, e));
        }
    }
}


/// Unmount a volume: `umount <mount_point>`.
pub(super) fn cmd_umount(args: &[&str]) {
    if !require_root() { return; }
    use crate::servers::filesystem::FILESYSTEM;
    if args.is_empty() {
        println!("Usage: umount <mount_point>");
        return;
    }
    let mut fs = FILESYSTEM.lock();
    match fs.unmount(args[0]) {
        Ok(_) => print_success(&format!("Unmounted '{}'", args[0])),
        Err(e) => print_error(&format!("Cannot unmount: {:?}", e)),
    }
}


/// Show disk usage (mounted filesystems)
pub(super) fn cmd_df() {
    use crate::servers::filesystem::FILESYSTEM;
    
    println!();
    println!("┌──────────────────────────────────────────────────────────┐");
    println!("│                    Disk Usage                            │");
    println!("├──────────────────────────────────────────────────────────┤");
    println!("│  Device       | Mount Point      | Type   | Size      |RO│");
    println!("├──────────────────────────────────────────────────────────┤");
    
    let fs = FILESYSTEM.lock();
    let mounts = fs.list_mounts();
    
    if mounts.is_empty() {
        println!("│  No filesystems mounted                                  │");
    } else {
        for mount in mounts {
            let size_mb = mount.total_size / (1024 * 1024);
            let ro_str = if mount.readonly { "Y" } else { "N" };
            println!("│  {:12} | {:16} | {:6} | {:6} MB | {}│", 
                mount.device, mount.mount_point, mount.fs_type, size_mb, ro_str);
        }
    }
    println!("└──────────────────────────────────────────────────────────┘");
    
    // Also show VFS stats
    let file_count = fs.file_count();
    let dir_count = fs.dir_count();
    drop(fs);
    
    println!("│  VFS: {} files, {} directories                           │", file_count, dir_count);
    println!("└──────────────────────────────────────────────────────────┘  ");
}

/// Filesystem integrity check. `fsck` reports; `fsck --repair` clears corrupt
/// entries (root only).
pub(super) fn cmd_fsck(args: &[&str]) {
    use crate::servers::mikrofs;
    let repair = args.iter().any(|a| *a == "--repair" || *a == "-r");
    if repair && !require_root() {
        return;
    }
    let r = mikrofs::fsck(repair);
    println!();
    println!("MikroFS integrity check:");
    println!("  files used : {}", r.used);
    println!("  corrupt    : {}", r.corrupt);
    if repair {
        println!("  repaired   : {}", r.repaired);
    }
    println!("  superblock : {}", if r.bad_magic { "BAD MAGIC" } else if r.bad_superblock { "CRC MISMATCH" } else { "ok" });
    if r.clean() {
        print_success("filesystem is clean");
    } else if repair {
        print_warning("repaired corrupt entries; re-run fsck to confirm");
    } else {
        print_warning("issues found — run `fsck --repair` (as root) to clear corrupt entries");
    }
}

// ===== Persistent Storage Commands =====


pub(super) fn cmd_mounts() {
    use crate::servers::mount;
    let list = mount::list();
    if list.is_empty() { println!("No mounts registered."); return; }
    println!("{:<20} {:<10} {:<12} {}", "Mount Point", "FS Type", "Flags", "Device");
    println!("{}", "-".repeat(65));
    for e in &list {
        println!("{:<20} {:<10} {:<12} {}", e.mount_point, alloc::format!("{:?}", e.fs_type), e.flags.0, e.device);
    }
}


pub(super) fn cmd_lsblk() {
    use crate::drivers::framework;
    let devices = framework::list_devices();
    if devices.is_empty() { println!("No devices registered."); return; }
    println!("{:<4} {:<12} {:<8} {:<8} {:<8} {:<8} {:<14} {:>5}", "ID", "Name", "Bus", "Class", "State", "Mode", "Driver", "PID");
    println!("{}", "-".repeat(84));
    for d in &devices {
        let state = alloc::format!("{:?}", d.state);
        println!(
            "{:<4} {:<12} {:<8} {:<8} {:<8} {:<8} {:<14} {:>5}",
            d.id,
            d.name,
            d.bus_type,
            d.class.as_str(),
            state,
            d.driver_mode.as_str(),
            d.driver_name.clone().unwrap_or_else(|| String::from("-")),
            d.owner_pid.map(|pid| alloc::format!("{}", pid)).unwrap_or_else(|| String::from("-")),
        );
    }
}

