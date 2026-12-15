//! `stat` — display file status. Ring-3 MikroOS coreutil.
#![no_std]
#![no_main]
#![feature(alloc_error_handler)]

extern crate alloc;

use alloc::string::String;

#[path = "../sys.rs"]
mod sys;
#[path = "../rt.rs"]
mod rt;
#[path = "../util.rs"]
mod util;

/// Format the low 9 bits of `mode` as a 3-digit octal string.
fn octal3(mode: u32) -> String {
    let m = mode & 0o777;
    let mut s = String::new();
    s.push((b'0' + ((m >> 6) & 7) as u8) as char);
    s.push((b'0' + ((m >> 3) & 7) as u8) as char);
    s.push((b'0' + (m & 7) as u8) as char);
    s
}

fn type_name(ft: u32) -> &'static str {
    match ft {
        sys::FT_REGULAR => "regular",
        sys::FT_DIRECTORY => "directory",
        sys::FT_SYMLINK => "symlink",
        sys::FT_BLOCKDEV => "block",
        sys::FT_CHARDEV => "char",
        sys::FT_MOUNTPOINT => "mount",
        _ => "unknown",
    }
}

#[no_mangle]
pub extern "C" fn rust_main(argc: usize, argv: *const *const u8) -> i32 {
    let args = util::argv_rest(argc, argv);
    if args.is_empty() {
        util::errln2("stat", "missing operand");
        return 1;
    }
    let mut status = 0;
    for a in args {
        let p = util::cstr(a);
        let mut st = sys::Stat::zeroed();
        if sys::stat(&p, &mut st) < 0 {
            sys::write(sys::STDERR, b"stat: ");
            sys::write(sys::STDERR, a);
            sys::write(sys::STDERR, b": cannot stat\r\n");
            status = 1;
            continue;
        }
        util::out("  File: ");
        util::outb(a);
        util::out("\r\n");
        util::out("  Size: ");
        util::out(&util::u64_str(st.size));
        util::out("\r\n");
        util::out("  Type: ");
        util::out(type_name(st.file_type));
        util::out("\r\n");
        util::out("  Mode: 0");
        util::out(&octal3(st.mode));
        util::out("\r\n");
        util::out("  Uid: ");
        util::out(&util::u64_str(st.uid as u64));
        util::out("  Gid: ");
        util::out(&util::u64_str(st.gid as u64));
        util::out("\r\n");
        util::out("Access: ");
        util::out(&util::unix_to_date(st.atime));
        util::out(" UTC\r\n");
        util::out("Modify: ");
        util::out(&util::unix_to_date(st.mtime));
        util::out(" UTC\r\n");
        util::out("Change: ");
        util::out(&util::unix_to_date(st.ctime));
        util::out(" UTC\r\n");
    }
    status
}
