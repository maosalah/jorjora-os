//! `whoami` — print the current user. Ring-3 MikroOS coreutil.
//!
//! Prints the logged-in username; with `-a` also shows uid/gid and role.
#![no_std]
#![no_main]
#![feature(alloc_error_handler)]

extern crate alloc;

#[path = "../sys.rs"]
mod sys;
#[path = "../rt.rs"]
mod rt;
#[path = "../util.rs"]
mod util;

#[no_mangle]
pub extern "C" fn rust_main(argc: usize, argv: *const *const u8) -> i32 {
    let verbose = util::argv_rest(argc, argv).iter().any(|a| *a == b"-a");

    let mut si = sys::SessionInfo::zeroed();
    if sys::session_info(&mut si) == 0 && si.has_session != 0 {
        let len = si.username.iter().position(|&b| b == 0).unwrap_or(si.username.len());
        util::outb(&si.username[..len]);
        if verbose {
            let role = match si.privilege { 0 => "guest", 1 => "user", 2 => "admin", 3 => "root", _ => "?" };
            util::out(" uid=");
            util::out(&util::u64_str(si.uid as u64));
            util::out(" gid=");
            util::out(&util::u64_str(si.gid as u64));
            util::out(" role=");
            util::out(role);
        }
        util::out("\r\n");
        return 0;
    }

    // No interactive session — fall back to the numeric uid.
    let uid = sys::getuid();
    if uid == 0 {
        util::out("root\r\n");
    } else {
        util::out(&util::u64_str(uid as u64));
        util::out("\r\n");
    }
    0
}
