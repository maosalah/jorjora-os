//! `keychain` — manage stored secrets (passwords, tokens, and — for the staged
//! TLS work — CA / client certificates). Backed by `/etc/keychain.db`.
//!
//! Usage:
//!   keychain list
//!   keychain add <service> <account> <secret> [--kind password|token]
//!   keychain get <service> <account>
//!   keychain rm  <service> <account>
//!   keychain import-ca <name> <pem-file>     # store a CA cert for later TLS use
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
#[path = "../keychain.rs"]
mod kc;

use alloc::string::String;
use kc::Entry;
use util::{out, outln, pad_right};

fn usage() {
    outln("Usage:");
    outln("  keychain list");
    outln("  keychain add <service> <account> <secret> [--kind password|token]");
    outln("  keychain get <service> <account>");
    outln("  keychain rm  <service> <account>");
    outln("  keychain import-ca <name> <pem-file>");
}

#[no_mangle]
pub extern "C" fn rust_main(argc: usize, argv: *const *const u8) -> i32 {
    let args = util::argv_rest(argc, argv);
    if args.is_empty() {
        usage();
        return 1;
    }

    match args[0] {
        b"list" | b"ls" => cmd_list(),
        b"add" | b"set" => cmd_add(&args[1..]),
        b"get" => cmd_get(&args[1..]),
        b"rm" | b"del" | b"delete" => cmd_rm(&args[1..]),
        b"import-ca" => cmd_import_ca(&args[1..]),
        _ => {
            usage();
            1
        }
    }
}

fn cmd_list() -> i32 {
    let all = kc::load();
    if all.is_empty() {
        outln("keychain is empty");
        return 0;
    }
    out(&pad_right("SERVICE", 24));
    out(&pad_right("ACCOUNT", 18));
    outln("KIND");
    for e in &all {
        out(&pad_right(&String::from_utf8_lossy(&e.service), 24));
        out(&pad_right(&String::from_utf8_lossy(&e.account), 18));
        outln(&e.kind);
    }
    0
}

fn cmd_add(args: &[&[u8]]) -> i32 {
    let mut kind = String::from("password");
    let mut pos: alloc::vec::Vec<&[u8]> = alloc::vec::Vec::new();
    let mut i = 0;
    while i < args.len() {
        if args[i] == b"--kind" {
            i += 1;
            if let Some(k) = args.get(i) {
                kind = String::from_utf8_lossy(k).into_owned();
            }
        } else {
            pos.push(args[i]);
        }
        i += 1;
    }
    if pos.len() < 3 {
        util::errln2("keychain add", "need <service> <account> <secret>");
        return 1;
    }
    let entry = Entry {
        service: pos[0].to_vec(),
        account: pos[1].to_vec(),
        kind,
        secret: pos[2].to_vec(),
    };
    match kc::upsert(entry) {
        Ok(()) => {
            outln("stored");
            0
        }
        Err(e) => {
            store_err("add", e);
            1
        }
    }
}

fn cmd_get(args: &[&[u8]]) -> i32 {
    if args.len() < 2 {
        util::errln2("keychain get", "need <service> <account>");
        return 1;
    }
    match kc::get(args[0], args[1]) {
        Some(e) => {
            sys::write(sys::STDOUT, &e.secret);
            outln("");
            0
        }
        None => {
            util::errln2("keychain get", "no such entry");
            1
        }
    }
}

fn cmd_rm(args: &[&[u8]]) -> i32 {
    if args.len() < 2 {
        util::errln2("keychain rm", "need <service> <account>");
        return 1;
    }
    match kc::remove(args[0], args[1]) {
        Ok(true) => {
            outln("removed");
            0
        }
        Ok(false) => {
            util::errln2("keychain rm", "no such entry");
            1
        }
        Err(e) => {
            store_err("rm", e);
            1
        }
    }
}

fn cmd_import_ca(args: &[&[u8]]) -> i32 {
    if args.len() < 2 {
        util::errln2("keychain import-ca", "need <name> <pem-file>");
        return 1;
    }
    let pem = match util::read_file(args[1]) {
        Ok(d) => d,
        Err(_) => {
            util::errln2("keychain import-ca", "cannot read pem file");
            return 1;
        }
    };
    let entry = Entry {
        service: b"_ca".to_vec(),
        account: args[0].to_vec(),
        kind: String::from("ca-cert"),
        secret: pem,
    };
    match kc::upsert(entry) {
        Ok(()) => {
            outln("CA certificate stored (will be used by TLS once enabled)");
            0
        }
        Err(e) => {
            store_err("import-ca", e);
            1
        }
    }
}

fn store_err(op: &str, e: i64) {
    let mut s = String::from("write failed (errno ");
    s.push_str(&util::u64_str((-e) as u64));
    s.push(')');
    util::errln2(&{
        let mut p = String::from("keychain ");
        p.push_str(op);
        p
    }, &s);
}
