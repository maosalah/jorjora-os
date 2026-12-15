//! `cat` — concatenate files to stdout. Ring-3 MikroOS coreutil.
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
    let files = util::argv_rest(argc, argv);

    // No arguments: copy stdin through to stdout.
    if files.is_empty() {
        let data = util::read_all(sys::STDIN);
        util::outb(&data);
        return 0;
    }

    let mut status = 0;
    for f in files {
        match util::read_file(f) {
            Ok(data) => util::outb(&data),
            Err(_) => {
                sys::write(sys::STDERR, b"cat: ");
                sys::write(sys::STDERR, f);
                sys::write(sys::STDERR, b": cannot open\r\n");
                status = 1;
            }
        }
    }
    status
}
