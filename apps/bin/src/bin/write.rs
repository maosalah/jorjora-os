//! `write` — write text to a file (truncating). MikroOS coreutil.
//!
//! Usage: `write <file> <text...>`. The text arguments are joined by spaces and a
//! trailing newline is added. Creates the file if missing, truncates if present.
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

fn run(argc: usize, argv: *const *const u8, append: bool) -> i32 {
    let args = util::argv_rest(argc, argv);
    if args.len() < 2 {
        util::errln2(if append { "append" } else { "write" }, "usage: <cmd> <file> <text...>");
        return 1;
    }
    let p = util::cstr(args[0]);
    let flags = sys::O_WRONLY | sys::O_CREAT | if append { sys::O_APPEND } else { sys::O_TRUNC };
    let fd = sys::open(&p, flags, 0o644);
    if fd < 0 {
        util::errln2(if append { "append" } else { "write" }, "cannot open file");
        return 1;
    }

    let mut first = true;
    for a in &args[1..] {
        if !first {
            sys::write(fd, b" ");
        }
        sys::write(fd, a);
        first = false;
    }
    sys::write(fd, b"\n");
    sys::close(fd);
    0
}

#[no_mangle]
pub extern "C" fn rust_main(argc: usize, argv: *const *const u8) -> i32 {
    run(argc, argv, false)
}
