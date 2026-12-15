use super::*;

/// Show all environment variables
pub(super) fn cmd_env() {
    use crate::shell::SHELL;
    
    let shell = SHELL.lock();
    
    println!();
    println!("Environment Variables:");
    println!("----------------------");
    for (key, value) in shell.env_vars.iter() {
        println!("{}={}", key, value);
    }
    println!();
}


/// Set/export environment variable
pub(super) fn cmd_export(args: &[&str]) {
    use crate::shell::SHELL;
    
    if args.is_empty() {
        // Show all exports (same as env)
        cmd_env();
        return;
    }
    
    // Parse VAR=value format
    let arg = args.join(" ");
    if let Some(pos) = arg.find('=') {
        let var_name = arg[..pos].trim().to_string();
        let var_value = arg[pos+1..].trim().to_string();
        
        if var_name.is_empty() {
            print_error("Variable name cannot be empty");
            return;
        }
        
        let mut shell = SHELL.lock();
        shell.env_vars.insert(var_name.clone(), var_value.clone());
        drop(shell);
        
        print_success(&format!("Set {}={}", var_name, var_value));
    } else {
        println!("Usage: export VAR=value");
        println!("Example: export NAME=MikroOS");
    }
}


/// Unset environment variable
pub(super) fn cmd_unset(args: &[&str]) {
    use crate::shell::SHELL;
    
    if args.is_empty() {
        println!("Usage: unset <variable>");
        return;
    }
    
    let var_name = args[0];
    let mut shell = SHELL.lock();
    
    if shell.env_vars.remove(var_name).is_some() {
        drop(shell);
        print_success(&format!("Unset {}", var_name));
    } else {
        drop(shell);
        print_warning(&format!("Variable not found: {}", var_name));
    }
}

// ===== Alias Commands =====


/// Show or create aliases
pub(super) fn cmd_alias(args: &[&str]) {
    use crate::shell::SHELL;
    
    if args.is_empty() {
        // Show all aliases
        let shell = SHELL.lock();
        println!();
        println!("Aliases:");
        println!("--------");
        for (name, value) in shell.aliases.iter() {
            println!("alias {}='{}'", name, value);
        }
        println!();
        return;
    }
    
    // Parse alias_name=command format
    let arg = args.join(" ");
    if let Some(pos) = arg.find('=') {
        let alias_name = arg[..pos].trim().to_string();
        let alias_value = arg[pos+1..].trim().trim_matches(|c| c == '\'' || c == '"').to_string();
        
        if alias_name.is_empty() {
            print_error("Alias name cannot be empty");
            return;
        }
        
        let mut shell = SHELL.lock();
        shell.aliases.insert(alias_name.clone(), alias_value.clone());
        drop(shell);
        
        print_success(&format!("Alias '{}' set to '{}'", alias_name, alias_value));
    } else {
        // Show specific alias
        let shell = SHELL.lock();
        if let Some(value) = shell.aliases.get(args[0]) {
            println!("alias {}='{}'", args[0], value);
        } else {
            print_warning(&format!("Alias not found: {}", args[0]));
        }
    }
}


/// Remove an alias
pub(super) fn cmd_unalias(args: &[&str]) {
    use crate::shell::SHELL;
    
    if args.is_empty() {
        println!("Usage: unalias <name>");
        return;
    }
    
    let alias_name = args[0];
    let mut shell = SHELL.lock();
    
    if shell.aliases.remove(alias_name).is_some() {
        drop(shell);
        print_success(&format!("Removed alias: {}", alias_name));
    } else {
        drop(shell);
        print_warning(&format!("Alias not found: {}", alias_name));
    }
}

// ===== Date/Time Commands =====


