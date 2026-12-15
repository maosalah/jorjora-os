use super::*;

// === File Attribute Commands ===


/// Flush the entire filesystem tree to persistent disk storage
pub(super) fn cmd_sync(_args: &[&str]) {
    println!("Syncing filesystem to persistent storage...");

    let synced = sync_tree_to_disk("/");
    if synced == 0 {
        print_info("No entries to sync");
        return;
    }
    
    let noun = if synced == 1 { "entry" } else { "entries" };
    print_success(&format!("Sync complete: {} {} saved to disk", synced, noun));
}

// ===== Environment Variable Commands =====


/// Alias for the userland editor (nano/vi/vim).
pub(super) fn cmd_nano(args: &[&str]) {
    let path = if args.is_empty() {
        String::from("/untitled")
    } else {
        resolve_path(args[0])
    };
    execute_program_entry("/System/bin/edit", alloc::vec![path], false);
}


