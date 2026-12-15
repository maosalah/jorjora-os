//! `env` — print the environment, or run a program with a modified one.
//! MikroOS coreutil.
//!
//! Usage: `env [-i] [-u NAME]... [NAME=VALUE]... [COMMAND [ARG]...]`
//!   (no command)  print `NAME=VALUE` lines
//!   -i            start from an empty environment
//!   -u NAME       remove NAME
//!   COMMAND       replace this process with COMMAND (exec in place, searched
//!                 in PATH) under the resulting environment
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

use alloc::vec::Vec;

#[no_mangle]
pub extern "C" fn rust_main(argc: usize, argv: *const *const u8) -> i32 {
    let args = util::argv_rest(argc, argv);
    let mut i = 0;
    let mut cleared = false;
    while i < args.len() {
        match args[i] {
            b"-i" | b"-" => {
                sys::env_set_block(&[]);
                cleared = true;
            }
            b"-u" => {
                i += 1;
                match args.get(i) {
                    Some(name) => {
                        sys::unsetenv(name);
                    }
                    None => {
                        util::errln2("env", "-u needs a name");
                        return 2;
                    }
                }
            }
            b"-h" | b"--help" => {
                util::outln("usage: env [-i] [-u NAME]... [NAME=VALUE]... [COMMAND [ARG]...]");
                return 0;
            }
            a if a.contains(&b'=') => {
                let eq = a.iter().position(|&b| b == b'=').unwrap();
                if eq == 0 || sys::setenv(&a[..eq], &a[eq + 1..]) < 0 {
                    util::errln2("env", "invalid assignment");
                    return 2;
                }
            }
            _ => break,
        }
        i += 1;
    }
    let _ = cleared;

    if i < args.len() {
        let mut nul: Vec<u8> = Vec::new();
        for a in &args[i..] {
            nul.extend_from_slice(a);
            nul.push(0);
        }
        let r = sys::execve(&nul, None);
        util::err("env: ");
        util::errln2(core::str::from_utf8(args[i]).unwrap_or("?"), if r == -2 { "not found" } else { "cannot execute" });
        return 127;
    }

    let mut buf = [0u8; sys::ENV_MAX_BYTES];
    let n = sys::environ(&mut buf);
    if n < 0 {
        return 1;
    }
    let n = (n as usize).min(buf.len());
    for (k, v) in sys::env_entries(&buf[..n]) {
        util::outb(k);
        util::outb(b"=");
        util::outb(v);
        util::outb(b"\r\n");
    }
    0
}
