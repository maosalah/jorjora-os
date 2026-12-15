use super::*;

/// Change directory with support for cd, cd -, cd .., cd ~
pub(super) fn cmd_cd(args: &[&str]) {
    use crate::shell::SHELL;
    use crate::servers::filesystem::FILESYSTEM;
    
    // Determine target path
    let target = if args.is_empty() {
        // cd with no args goes to root (home)
        String::from("/")
    } else {
        match args[0] {
            "-" => {
                // cd - : go to previous directory
                let shell = SHELL.lock();
                shell.previous_dir.clone()
            }
            "~" => {
                // cd ~ : go to home (root in our case)
                String::from("/")
            }
            path => {
                // Resolve the path (handles .., ., relative paths)
                normalize_path(path)
            }
        }
    };
    
    // Verify directory exists
    let fs = FILESYSTEM.lock();
    match fs.read_dir(&target) {
        Ok(_) => {
            drop(fs);
            let mut shell = SHELL.lock();
            // Save current as previous before changing
            shell.previous_dir = shell.current_dir.clone();
            shell.current_dir = target;
        }
        Err(_) => {
            print_error(&format!("Directory not found: {}", target));
        }
    }
}


/// Push directory onto stack and change to new directory
pub(super) fn cmd_pushd(args: &[&str]) {
    use crate::shell::SHELL;
    use crate::servers::filesystem::FILESYSTEM;
    
    if args.is_empty() {
        // pushd with no args swaps top of stack with current
        let mut shell = SHELL.lock();
        if shell.dir_stack.is_empty() {
            drop(shell);
            print_error("Directory stack is empty");
            return;
        }
        let top = shell.dir_stack.pop().unwrap();
        let current = shell.current_dir.clone();
        shell.dir_stack.push(current);
        shell.previous_dir = shell.current_dir.clone();
        shell.current_dir = top.clone();
        drop(shell);
        println!("{}", top);
        return;
    }
    
    let target = normalize_path(args[0]);
    
    // Verify directory exists
    let fs = FILESYSTEM.lock();
    match fs.read_dir(&target) {
        Ok(_) => {
            drop(fs);
            let mut shell = SHELL.lock();
            // Push current directory onto stack
            let current = shell.current_dir.clone();
            shell.dir_stack.push(current.clone());
            shell.previous_dir = current;
            shell.current_dir = target.clone();
            drop(shell);
            // Show the stack
            cmd_dirs();
        }
        Err(_) => {
            print_error(&format!("Directory not found: {}", target));
        }
    }
}


/// Pop directory from stack and change to it
pub(super) fn cmd_popd() {
    use crate::shell::SHELL;
    
    let mut shell = SHELL.lock();
    
    if shell.dir_stack.is_empty() {
        drop(shell);
        print_error("Directory stack is empty");
        return;
    }
    
    let target = shell.dir_stack.pop().unwrap();
    shell.previous_dir = shell.current_dir.clone();
    shell.current_dir = target.clone();
    drop(shell);
    
    // Show the stack
    cmd_dirs();
}


/// Show directory stack
pub(super) fn cmd_dirs() {
    use crate::shell::SHELL;
    
    let shell = SHELL.lock();
    print!("{}", shell.current_dir);
    for dir in shell.dir_stack.iter().rev() {
        print!(" {}", dir);
    }
    println!();
}


