//! `chmod` — change file mode bits. Ring-3 MikroOS coreutil.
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

/// Parse an octal string (e.g. "644") into a mode value.
fn parse_octal(b: &[u8]) -> Option<u32> {
    if b.is_empty() {
        return None;
    }
    let mut n: u32 = 0;
    for &c in b {
        if !(b'0'..=b'7').contains(&c) {
            return None;
        }
        n = n.checked_mul(8)?.checked_add((c - b'0') as u32)?;
    }
    Some(n)
}

#[no_mangle]
pub extern "C" fn rust_main(argc: usize, argv: *const *const u8) -> i32 {
    let args = util::argv_rest(argc, argv);
    if args.len() < 2 {
        util::errln2("chmod", "usage: chmod MODE PATH...");
        return 1;
    }

    let mode = match parse_octal(args[0]) {
        Some(m) => m,
        None => {
            sys::write(sys::STDERR, b"chmod: invalid mode: ");
            sys::write(sys::STDERR, args[0]);
            sys::write(sys::STDERR, b"\r\n");
            return 1;
        }
    };

    let mut status = 0;
    for a in &args[1..] {
        let p = util::cstr(a);
        if sys::chmod(&p, mode) < 0 {
            sys::write(sys::STDERR, b"chmod: ");
            sys::write(sys::STDERR, a);
            sys::write(sys::STDERR, b": failed\r\n");
            status = 1;
        }
    }
    status
}
