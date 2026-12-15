use super::*;

/// Hide a file or directory
pub(super) fn cmd_hide(args: &[&str]) {
    use crate::servers::filesystem::FILESYSTEM;
    
    if args.is_empty() {
        println!("Usage: hide <file>");
        return;
    }
    
    let path = resolve_path(args[0]);
    
    {
        let mut fs = FILESYSTEM.lock();
        match fs.set_hidden(&path, true) {
            Ok(_) => print_success(&format!("Hidden: {}", path)),
            Err(e) => {
                print_error(&format!("Cannot hide: {:?}", e));
                return;
            }
        }
    }
    
    // Sync to persistent storage
    sync_to_disk(&path);
}


/// Unhide a file or directory
pub(super) fn cmd_unhide(args: &[&str]) {
    use crate::servers::filesystem::FILESYSTEM;
    
    if args.is_empty() {
        println!("Usage: unhide <file>");
        return;
    }
    
    let path = resolve_path(args[0]);
    
    {
        let mut fs = FILESYSTEM.lock();
        match fs.set_hidden(&path, false) {
            Ok(_) => print_success(&format!("Unhidden: {}", path)),
            Err(e) => {
                print_error(&format!("Cannot unhide: {:?}", e));
                return;
            }
        }
    }
    
    // Sync to persistent storage
    sync_to_disk(&path);
}


/// Lock a file (prevent modifications)
pub(super) fn cmd_lock(args: &[&str]) {
    use crate::servers::filesystem::FILESYSTEM;
    
    if args.is_empty() {
        println!("Usage: lock <file>");
        println!("  Prevents file from being modified or deleted");
        return;
    }
    
    let path = resolve_path(args[0]);
    
    {
        let mut fs = FILESYSTEM.lock();
        match fs.lock_file(&path) {
            Ok(_) => print_success(&format!("Locked: {}", path)),
            Err(e) => {
                print_error(&format!("Cannot lock: {:?}", e));
                return;
            }
        }
    }
    
    // Sync to persistent storage
    sync_to_disk(&path);
}


/// Unlock a file
pub(super) fn cmd_unlock(args: &[&str]) {
    use crate::servers::filesystem::FILESYSTEM;
    
    if args.is_empty() {
        println!("Usage: unlock <file>");
        return;
    }
    
    let path = resolve_path(args[0]);
    
    {
        let mut fs = FILESYSTEM.lock();
        match fs.unlock_file(&path) {
            Ok(_) => print_success(&format!("Unlocked: {}", path)),
            Err(e) => {
                print_error(&format!("Cannot unlock: {:?}", e));
                return;
            }
        }
    }
    
    // Sync to persistent storage
    sync_to_disk(&path);
}


/// Manage file tags
pub(super) fn cmd_tag(args: &[&str]) {
    use crate::servers::filesystem::FILESYSTEM;
    
    if args.is_empty() {
        println!("Usage: tag <file> [add|remove|list] [tagname]");
        println!("Examples:");
        println!("  tag file.txt list          - List tags");
        println!("  tag file.txt add important - Add tag");
        println!("  tag file.txt remove old    - Remove tag");
        return;
    }
    
    let path = resolve_path(args[0]);
    let action = args.get(1).unwrap_or(&"list");
    let mut should_sync = false;
    
    {
        let mut fs = FILESYSTEM.lock();
        
        match *action {
            "add" => {
                if args.len() < 3 {
                    print_error("Usage: tag <file> add <tagname>");
                    return;
                }
                match fs.add_tag(&path, args[2]) {
                    Ok(_) => {
                        print_success(&format!("Added tag '{}' to {}", args[2], path));
                        should_sync = true;
                    }
                    Err(e) => print_error(&format!("Cannot add tag: {:?}", e)),
                }
            }
            "remove" | "rm" => {
                if args.len() < 3 {
                    print_error("Usage: tag <file> remove <tagname>");
                    return;
                }
                match fs.remove_tag(&path, args[2]) {
                    Ok(_) => {
                        print_success(&format!("Removed tag '{}' from {}", args[2], path));
                        should_sync = true;
                    }
                    Err(e) => print_error(&format!("Cannot remove tag: {:?}", e)),
                }
            }
            "list" | _ => {
                match fs.get_tags(&path) {
                    Ok(tags) => {
                        if tags.is_empty() {
                            println!("No tags on {}", path);
                        } else {
                            println!("Tags on {}: {}", path, tags.join(", "));
                        }
                    }
                    Err(e) => print_error(&format!("Cannot get tags: {:?}", e)),
                }
            }
        }
    }
    
    // Sync to persistent storage if modified
    if should_sync {
        sync_to_disk(&path);
    }
}


/// Show/set file attributes
pub(super) fn cmd_attr(args: &[&str]) {
    use crate::servers::filesystem::FILESYSTEM;
    
    if args.is_empty() {
        println!("Usage: attr <file> [+/-h] [+/-l]");
        println!("  +h  Set hidden    -h  Clear hidden");
        println!("  +l  Set locked    -l  Clear locked");
        println!("Example: attr file.txt +h +l");
        return;
    }
    
    let path = resolve_path(args[0]);
    
    // If no flags, show current attributes
    if args.len() == 1 {
        let fs = FILESYSTEM.lock();
        match fs.stat(&path) {
            Ok(info) => {
                println!("Attributes for {}:", path);
                println!("  Hidden: {}", if info.hidden { "Yes" } else { "No" });
                println!("  Locked: {}", if info.locked { "Yes" } else { "No" });
                println!("  Read:   {}", if info.permissions.read { "Yes" } else { "No" });
                println!("  Write:  {}", if info.permissions.write { "Yes" } else { "No" });
                println!("  Exec:   {}", if info.permissions.execute { "Yes" } else { "No" });
                if !info.tags.is_empty() {
                    println!("  Tags:   {}", info.tags.join(", "));
                }
            }
            Err(e) => print_error(&format!("Cannot get attributes: {:?}", e)),
        }
        return;
    }
    
    // Apply flags
    {
        let mut fs = FILESYSTEM.lock();
        for flag in &args[1..] {
            match *flag {
                "+h" => { let _ = fs.set_hidden(&path, true); }
                "-h" => { let _ = fs.set_hidden(&path, false); }
                "+l" => { let _ = fs.lock_file(&path); }
                "-l" => { let _ = fs.unlock_file(&path); }
                _ => print_warning(&format!("Unknown flag: {}", flag)),
            }
        }
    }
    print_success(&format!("Attributes updated for {}", path));
    
    // Sync to persistent storage
    sync_to_disk(&path);
}


