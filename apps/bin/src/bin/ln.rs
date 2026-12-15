//! `ln` — create a symbolic link. MikroOS coreutil.
//!
//! Usage: `ln -s <target> <link>`. Only symbolic links are supported.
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
    let mut symbolic = false;
    let mut positional: alloc::vec::Vec<&[u8]> = alloc::vec::Vec::new();
    for a in util::argv_rest(argc, argv) {
        if a == b"-s" {
            symbolic = true;
        } else if !a.is_empty() && a[0] != b'-' {
            positional.push(a);
        }
    }

    if !symbolic {
        util::errln2("ln", "only symbolic links supported: ln -s <target> <link>");
        return 1;
    }
    if positional.len() != 2 {
        util::errln2("ln", "usage: ln -s <target> <link>");
        return 1;
    }

    if sys::symlink(positional[0], positional[1]) < 0 {
        util::errln2("ln", "failed to create link");
        return 1;
    }
    0
}
