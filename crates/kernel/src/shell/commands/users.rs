use super::*;

pub(super) fn cmd_sudo(args: &[&str]) {
    use crate::kernel::users::USER_MANAGER;

    if args.is_empty() {
        println!("Usage: sudo <command> [args...]");
        println!("       sudo -l         - list sudo privileges");
        return;
    }

    // sudo -l : show whether current user can sudo
    if args[0] == "-l" {
        let mgr = USER_MANAGER.lock();
        let can = mgr.can_sudo();
        if let Some(s) = mgr.current_session() {
            if can {
                print_success(&alloc::format!(
                    "User '{}' may run sudo on this host.", s.username
                ));
            } else {
                print_error(&alloc::format!(
                    "User '{}' is NOT in the sudoers file.", s.username
                ));
            }
        }
        return;
    }

    {
        let mgr = USER_MANAGER.lock();
        // Already root – no password needed
        if mgr.is_root() {
            drop(mgr);
            let cmd = args[0];
            execute(cmd, &args[1..]);
            return;
        }
        if !mgr.can_sudo() {
            let name = mgr.current_session()
                .map(|s| s.username.clone())
                .unwrap_or_else(|| String::from("unknown"));
            drop(mgr);
            print_error(&alloc::format!(
                "{} is not in the sudoers file. This incident will be reported.", name
            ));
            return;
        }
        let name = mgr.current_session()
            .map(|s| s.username.clone())
            .unwrap_or_else(|| String::from("user"));
        drop(mgr);

        let cmd_vec: Vec<String> = args.iter().map(|s| String::from(*s)).collect();
        {
            let mut shell = SHELL.lock();
            shell.password_mode  = true;
            shell.password_buf   = String::new();
            shell.pending_action = PendingPasswordAction::Sudo(cmd_vec);
        }
        print!("[sudo] password for {}: ", name);
    }
}


/// Internal: run a command elevated after sudo password was collected.
pub fn do_sudo_run(password: &str, cmd_args: &[String]) {
    use crate::kernel::users::USER_MANAGER;

    {
        let mut mgr = USER_MANAGER.lock();
        match mgr.authenticate_sudo(password) {
            Ok(())  => {}
            Err(e)  => {
                print_error(&alloc::format!("sudo: {}", e));
                return;
            }
        }
    }

    if cmd_args.is_empty() { return; }

    let cmd  = cmd_args[0].as_str();
    let rest: Vec<&str> = cmd_args[1..].iter().map(|s| s.as_str()).collect();

    execute(cmd, &rest);

    // Drop sudo elevation after command returns
    USER_MANAGER.lock().end_sudo();
}

// ============================================================
// User management commands
// ============================================================


pub(super) fn cmd_login(args: &[&str]) {
    if args.is_empty() {
        println!("Usage: login <username>");
        return;
    }
    let username = args[0].to_string();
    // Enter password prompt (mask input like Linux)
    {
        let mut shell = SHELL.lock();
        shell.password_mode  = true;
        shell.password_buf   = String::new();
        shell.pending_action = PendingPasswordAction::Login(username);
    }
    print!("Password: ");
}


/// Internal: complete login after password collected
pub fn do_login(username: &str, password: &str) {
    use crate::kernel::users::USER_MANAGER;
    let result = {
        let mut mgr = USER_MANAGER.lock();
        let res = mgr.login(username, password);
        // capture remaining attempts for warning
        let remaining = if res.is_err() {
            let uid = mgr.get_user_by_name(username).map(|u| u.uid).unwrap_or(u32::MAX);
            let failures = mgr.failed_logins_for(uid);
            3u32.saturating_sub(failures)
        } else { 3 };
        (res, remaining)
    };
    match result.0 {
        Ok(uid) => {
            print_success(&alloc::format!("Welcome, {}! (uid={})", username, uid));
            let mut shell = SHELL.lock();
            shell.env_vars.insert(alloc::string::String::from("USER"),
                alloc::string::String::from(username));
        }
        Err(e) => {
            print_error(&alloc::format!("Login failed: {}", e));
            if result.1 > 0 {
                print_warning(&alloc::format!("{} attempt(s) remaining before lockout", result.1));
            }
        }
    }
}


pub(super) fn cmd_logout() {
    use crate::kernel::users::USER_MANAGER;
    USER_MANAGER.lock().logout();
    print_info("Logged out. Session cleared.");
}


pub(super) fn cmd_passwd(args: &[&str]) {
    use crate::kernel::users::USER_MANAGER;

    // Determine target username
    let target = if args.is_empty() {
        USER_MANAGER.lock().current_session()
            .map(|s| s.username.clone())
            .unwrap_or_default()
    } else {
        // Root can change any user's password
        let caller_uid = USER_MANAGER.lock().current_uid();
        let target_uid = USER_MANAGER.lock()
            .get_user_by_name(args[0]).map(|u| u.uid).unwrap_or(u32::MAX);
        if caller_uid != 0 && caller_uid != target_uid {
            print_error("Permission denied. Use sudo passwd <user> to change others\' passwords.");
            return;
        }
        args[0].to_string()
    };

    if target.is_empty() {
        print_error("No active session");
        return;
    }

    // Prompt for new password interactively
    {
        let mut shell = SHELL.lock();
        shell.password_mode  = true;
        shell.password_buf   = String::new();
        shell.pending_action = PendingPasswordAction::PasswdNew(target.clone());
    }
    print!("New password for {}: ", target);
}


/// Internal: set password after it was collected via prompt
pub fn do_passwd_set(username: &str, new_password: &str) {
    use crate::kernel::users::USER_MANAGER;
    let res = USER_MANAGER.lock().passwd(username, new_password);
    match res {
        Ok(())  => {
            print_success(&alloc::format!("Password changed for '{}'", username));
            crate::kernel::users::save_to_disk();
        }
        Err(e)  => print_error(e),
    }
}


pub(super) fn cmd_useradd(args: &[&str]) {
    if !require_root() { return; }
    use crate::kernel::users::{USER_MANAGER, Privilege};

    if args.is_empty() {
        println!("Usage: useradd <username> [password] [--role user|admin|root]");
        return;
    }
    let username = args[0];
    let password = args.get(1).copied().unwrap_or("changeme");

    let role_str = args.windows(2)
        .find(|w| w[0] == "--role")
        .and_then(|w| w.get(1).copied())
        .unwrap_or("user");

    let privilege = Privilege::from_str(role_str).unwrap_or(Privilege::User);

    let res = USER_MANAGER.lock().add_user(username, password, privilege);
    match res {
        Ok(uid) => {
            print_success(&alloc::format!(
                "User '{}' created (uid={}, role={})", username, uid, role_str
            ));
            crate::kernel::users::save_to_disk();
        }
        Err(e)  => print_error(e),
    }
}


pub(super) fn cmd_userdel(args: &[&str]) {
    if !require_root() { return; }
    use crate::kernel::users::USER_MANAGER;

    if args.is_empty() {
        println!("Usage: userdel <username>");
        return;
    }
    let res = USER_MANAGER.lock().del_user(args[0]);
    match res {
        Ok(())  => {
            print_success(&alloc::format!("User '{}' deleted", args[0]));
            crate::kernel::users::save_to_disk();
        }
        Err(e)  => print_error(e),
    }
}


pub(super) fn cmd_usermod(args: &[&str]) {
    if !require_root() { return; }
    use crate::kernel::users::{USER_MANAGER, Privilege};

    if args.len() < 2 {
        println!("Usage: usermod <username> [--lock] [--unlock] [--role <role>] [--addgroup <group>]");
        return;
    }
    let username = args[0];
    let flags    = &args[1..];

    let mut mgr = USER_MANAGER.lock();

    if flags.contains(&"--lock") {
        match mgr.lock_user(username) {
            Ok(())  => { print_success(&alloc::format!("User '{}' locked", username)); }
            Err(e)  => { print_error(e); }
        }
    }
    if flags.contains(&"--unlock") {
        match mgr.unlock_user(username) {
            Ok(())  => { print_success(&alloc::format!("User '{}' unlocked", username)); }
            Err(e)  => { print_error(e); }
        }
    }
    if let Some(pos) = flags.iter().position(|&f| f == "--role") {
        if let Some(&role_str) = flags.get(pos + 1) {
            match Privilege::from_str(role_str) {
                Some(priv_) => {
                    match mgr.set_privilege(username, priv_) {
                        Ok(())  => print_success(&alloc::format!(
                            "Role of '{}' set to '{}'", username, role_str
                        )),
                        Err(e)  => print_error(e),
                    }
                }
                None => print_error("Unknown role. Use: guest|user|admin|root"),
            }
        } else {
            print_error("--role requires an argument");
        }
    }
    if let Some(pos) = flags.iter().position(|&f| f == "--addgroup") {
        if let Some(&grp) = flags.get(pos + 1) {
            match mgr.usermod_add_group(username, grp) {
                Ok(())  => print_success(&alloc::format!("Added '{}' to group '{}'", username, grp)),
                Err(e)  => print_error(e),
            }
        } else {
            print_error("--addgroup requires an argument");
        }
    }

    drop(mgr); // release before re-locking inside save_to_disk()
    crate::kernel::users::save_to_disk();
}


pub(super) fn cmd_users() {
    use crate::kernel::users::USER_MANAGER;
    let mgr = USER_MANAGER.lock();
    let users = mgr.list_users();
    println!();
    println!(" UID    Username        Role     Home");
    println!(" ─────  ──────────────  ───────  ──────────────────────");
    let mut sorted: Vec<_> = users.into_iter().collect();
    sorted.sort_by_key(|u| u.uid);
    for u in sorted {
        println!(" {:>5}  {:14}  {:7}  {}  {}",
            u.uid,
            u.username,
            u.privilege.as_str(),
            u.home_dir,
            if u.locked { "[LOCKED]" } else { "" },
        );
    }
    println!();
}


pub(super) fn cmd_groups(args: &[&str]) {
    use crate::kernel::users::USER_MANAGER;
    let mgr = USER_MANAGER.lock();

    if args.is_empty() {
        // Show all groups
        let groups = mgr.list_groups();
        println!();
        println!(" GID    Name            Members");
        println!(" ─────  ──────────────  ─────────────────────────");
        let mut sorted: Vec<_> = groups.into_iter().collect();
        sorted.sort_by_key(|g| g.gid);
        for g in sorted {
            let members: Vec<String> = g.members.iter()
                .filter_map(|&uid| mgr.get_user_by_uid(uid).map(|u| u.username.clone()))
                .collect();
            println!(" {:>5}  {:14}  {}", g.gid, g.name, members.join(", "));
        }
        println!();
    } else {
        // Show groups for a specific user
        let username = args[0];
        match mgr.get_user_by_name(username) {
            Some(u) => {
                let grps = mgr.groups_for_uid(u.uid);
                let names: Vec<&str> = grps.iter().map(|g| g.name.as_str()).collect();
                println!("{}: {}", username, names.join(" "));
            }
            None => print_error("User not found"),
        }
    }
}


pub(super) fn cmd_su(args: &[&str]) {
    // Determine which user to switch to
    let username = args.get(0).copied().unwrap_or("root").to_string();

    // If the target is root AND we are already root, skip password
    {
        use crate::kernel::users::USER_MANAGER;
        let mgr = USER_MANAGER.lock();
        if mgr.is_root() && username == "root" {
            drop(mgr);
            print_info("Already root.");
            return;
        }
        // Check target user exists
        if mgr.get_user_by_name(&username).is_none() {
            drop(mgr);
            print_error(&alloc::format!("su: user '{}' does not exist", username));
            return;
        }
    }

    // Prompt for password
    {
        let mut shell = SHELL.lock();
        shell.password_mode  = true;
        shell.password_buf   = String::new();
        shell.pending_action = PendingPasswordAction::Su(username.clone());
    }
    print!("Password: ");
}


/// Internal: complete su after password collected
pub fn do_su_with_password(username: &str, password: &str) {
    use crate::kernel::users::USER_MANAGER;
    let result = {
        let mut mgr = USER_MANAGER.lock();
        let res = mgr.login(username, password);
        let remaining = if res.is_err() {
            let uid = mgr.get_user_by_name(username).map(|u| u.uid).unwrap_or(u32::MAX);
            let failures = mgr.failed_logins_for(uid);
            3u32.saturating_sub(failures)
        } else { 3 };
        (res, remaining)
    };
    match result.0 {
        Ok(uid) => {
            print_success(&alloc::format!("Switched to '{}' (uid={})", username, uid));
            let mut shell = SHELL.lock();
            shell.env_vars.insert(
                alloc::string::String::from("USER"),
                alloc::string::String::from(username),
            );
        }
        Err(e) => {
            print_error(&alloc::format!("su: {}", e));
            if result.1 > 0 {
                print_warning(&alloc::format!("{} attempt(s) remaining before lockout", result.1));
            }
        }
    }
}

// ============================================================
// Production Kernel Command Implementations
// ============================================================


