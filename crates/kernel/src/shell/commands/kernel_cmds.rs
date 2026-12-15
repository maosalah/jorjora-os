use super::*;

pub(super) fn cmd_lsmod() {
    use crate::kernel::modules;
    let list = modules::list();
    if list.is_empty() {
        println!("No modules loaded.");
        return;
    }
    println!("{:<6} {:<24} {:<12} {:<8} {}", "ID", "Name", "State", "RefCnt", "Version");
    println!("{}", "-".repeat(70));
    for info in &list {
        println!("{:<6} {:<24} {:<12} {:<8} {}", info.id, info.name, info.state, info.ref_count, info.version);
    }
}


pub(super) fn cmd_modload(args: &[&str]) {
    if args.is_empty() { print_error("Usage: modload <name>"); return; }
    let name = args[0];
    use crate::kernel::modules;
    // Look up by name
    let id = modules::list().iter().find(|m| m.name == name).map(|m| m.id);
    match id {
        Some(id) => match modules::load(id) {
            Ok(()) => print_success(&alloc::format!("Module '{}' loaded", name)),
            Err(e) => print_error(&alloc::format!("Load failed: {}", e)),
        },
        None => print_error(&alloc::format!("Module '{}' not found", name)),
    }
}


pub(super) fn cmd_modunload(args: &[&str]) {
    if args.is_empty() { print_error("Usage: modunload <id>"); return; }
    let id: u32 = match args[0].parse() {
        Ok(v) => v,
        Err(_) => { print_error("Invalid ID"); return; }
    };
    use crate::kernel::modules;
    match modules::unload(id) {
        Ok(()) => print_success(&alloc::format!("Module {} unloaded", id)),
        Err(e) => print_error(&alloc::format!("Unload failed: {}", e)),
    }
}


pub(super) fn cmd_smpinfo() {
    use crate::kernel::smp;
    let count = smp::cpu_count();
    println!("Online CPUs: {}", count);
    for cpu in smp::cpu_list() {
        println!("  CPU {:>2}  APIC-ID {:>3}  {}", cpu.cpu_id, cpu.apic_id,
            if cpu.is_bsp { "(BSP)" } else { "" });
    }
}


pub(super) fn cmd_sandbox(args: &[&str]) {
    use crate::kernel::sandbox::{self, SandboxLevel};
    if args.len() < 2 {
        print_error("Usage: sandbox <pid> <none|audit|restricted|strict>");
        return;
    }
    let pid: u64 = match args[0].parse() {
        Ok(v) => v,
        Err(_) => { print_error("Invalid PID"); return; }
    };
    let level = match args[1] {
        "none"       => SandboxLevel::None,
        "audit"      => SandboxLevel::Audit,
        "restricted" => SandboxLevel::Restricted,
        "strict"     => SandboxLevel::Strict,
        _ => { print_error("Level must be: none | audit | restricted | strict"); return; }
    };
    sandbox::create(pid, level);
    print_success(&alloc::format!("Sandbox created for PID {} level {:?}", pid, level));
}


pub(super) fn cmd_lssec() {
    use crate::kernel::sandbox;
    let list = sandbox::list();
    if list.is_empty() { println!("No sandboxes active."); return; }
    println!("{:<10} {:<12}", "PID", "Level");
    println!("{}", "-".repeat(24));
    for (pid, level) in &list {
        println!("{:<10} {:?}", pid, level);
    }
}


pub(super) fn cmd_quota(args: &[&str]) {
    use crate::servers::quota;
    let uid: u32 = args.first().and_then(|s| s.parse().ok()).unwrap_or(0);
    match quota::get_usage(uid) {
        Some(u) => {
            println!("Quota for UID {}:", uid);
            println!("  Bytes used  : {}", u.bytes_used);
            println!("  Inodes used : {}", u.inodes_used);
        }
        None => println!("No quota data for UID {}", uid),
    }
}


pub(super) fn cmd_setquota(args: &[&str]) {
    if args.len() < 3 {
        print_error("Usage: setquota <uid> <soft_mb> <hard_mb>");
        return;
    }
    let uid: u32  = match args[0].parse() { Ok(v) => v, Err(_) => { print_error("Bad UID"); return; }};
    let soft: u64 = match args[1].parse::<u64>() { Ok(v) => v, Err(_) => { print_error("Bad soft"); return; }};
    let hard: u64 = match args[2].parse::<u64>() { Ok(v) => v, Err(_) => { print_error("Bad hard"); return; }};
    use crate::servers::quota;
    quota::set_limits(uid, soft, hard);
    print_success(&alloc::format!("Quota set for UID {}: soft={}MB hard={}MB", uid, args[1], args[2]));
}


pub(super) fn cmd_flock(args: &[&str]) {
    use crate::servers::filelock::{self, LockType};
    use crate::kernel::users::USER_MANAGER;
    if args.is_empty() { print_error("Usage: flock <file> [sh|ex|un]"); return; }
    let path = args[0];
    let lock_type = match args.get(1).copied().unwrap_or("sh") {
        "ex" => LockType::Exclusive,
        "un" => LockType::Unlock,
        _    => LockType::Shared,
    };
    let pid = USER_MANAGER.lock().current_session().map(|s| s.uid as u64).unwrap_or(0);
    match filelock::flock(path, pid, lock_type) {
        Ok(()) => print_success("Lock acquired"),
        Err(e) => print_error(&alloc::format!("flock failed: {}", e)),
    }
}


pub(super) fn cmd_lslocks() {
    use crate::servers::filelock;
    let locks = filelock::list_locks();
    if locks.is_empty() { println!("No active locks."); return; }
    println!("{:<40} {:<10} {}", "File", "FLock", "Byte-ranges");
    println!("{}", "-".repeat(60));
    for (path, state) in &locks {
        let flock_info = match state.flock_holder {
            Some((pid, ref lt)) => alloc::format!("pid={} {:?}", pid, lt),
            None => "-".into(),
        };
        println!("{:<40} {:<20} {}", path, flock_info, state.byte_locks.len());
    }
}


pub(super) fn cmd_encrypt(args: &[&str]) {
    use crate::servers::{encrypt, filesystem::FILESYSTEM, mikrofs};
    if args.len() < 2 {
        print_error("Usage: encrypt <file> <passphrase>");
        return;
    }
    // Root only: this installs the system-wide session key and rewrites the
    // file through MikroFS directly, bypassing the VFS permission checks (the
    // GUI terminal reaches this as any user via SHELL_BRIDGE). A wrong
    // passphrase is not detectable, so `decrypt` would also overwrite another
    // user's file with garbage.
    if !super::require_root() {
        return;
    }
    let path = super::resolve_path(args[0]);
    let passphrase = args[1];
    let disk_name = match super::get_disk_name(&path) {
        Some(n) => n,
        None => { print_error("encrypt: path is not persistable"); return; }
    };

    // Install the session key (derived from the passphrase + volume salt).
    encrypt::unlock(passphrase.as_bytes());

    // Ensure the current plaintext is on disk (creates the entry if needed),
    // then flag it encrypted and rewrite — write_file now emits ciphertext.
    super::sync_to_disk(&path);
    let content = {
        let fs = FILESYSTEM.lock();
        match fs.read_file(&path) {
            Ok(d) => d.to_vec(),
            Err(_) => { print_error("encrypt: cannot read file"); return; }
        }
    };
    if let Err(e) = mikrofs::set_encrypted(&disk_name, true) {
        print_error(&alloc::format!("encrypt: {}", e));
        return;
    }
    if let Err(e) = mikrofs::write_file(&disk_name, &content) {
        print_error(&alloc::format!("encrypt: {}", e));
        return;
    }
    print_success(&alloc::format!(
        "'{}' encrypted on disk (AES-256-XTS); volume unlocked this session",
        path
    ));
}


pub(super) fn cmd_decrypt(args: &[&str]) {
    use crate::servers::{encrypt, filesystem::FILESYSTEM, mikrofs};
    if args.len() < 2 {
        print_error("Usage: decrypt <file> <passphrase>");
        return;
    }
    // Root only: this installs the system-wide session key and rewrites the
    // file through MikroFS directly, bypassing the VFS permission checks (the
    // GUI terminal reaches this as any user via SHELL_BRIDGE). A wrong
    // passphrase is not detectable, so `decrypt` would also overwrite another
    // user's file with garbage.
    if !super::require_root() {
        return;
    }
    let path = super::resolve_path(args[0]);
    let passphrase = args[1];
    let disk_name = match super::get_disk_name(&path) {
        Some(n) => n,
        None => { print_error("decrypt: path is not persistable"); return; }
    };

    // Install the session key so the encrypted sectors can be read back.
    encrypt::unlock(passphrase.as_bytes());

    let plaintext = match mikrofs::read_file(&disk_name) {
        Ok(d) => d,
        Err(e) => { print_error(&alloc::format!("decrypt: {} (wrong passphrase?)", e)); return; }
    };

    // Clear the flag and rewrite as plaintext, then refresh the VFS copy.
    if let Err(e) = mikrofs::set_encrypted(&disk_name, false) {
        print_error(&alloc::format!("decrypt: {}", e));
        return;
    }
    if let Err(e) = mikrofs::write_file(&disk_name, &plaintext) {
        print_error(&alloc::format!("decrypt: {}", e));
        return;
    }
    {
        let mut fs = FILESYSTEM.lock();
        let _ = fs.write_file(&path, &plaintext);
    }
    print_success(&alloc::format!("'{}' decrypted on disk", path));
}


