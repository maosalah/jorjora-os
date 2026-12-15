#![no_std]
#![no_main]
#![feature(alloc_error_handler)]

extern crate alloc;

use alloc::string::String;
use alloc::vec::Vec;

#[path = "../sys.rs"]
mod sys;
#[path = "../rt.rs"]
mod rt;

/// Print the lines of `data` containing `pattern` (prefixed with `prefix:` when
/// several files are searched).
fn grep_data(pattern: &str, data: &[u8], prefix: Option<&[u8]>) {
    let text = String::from_utf8_lossy(data);

    for line in text.lines() {
        if line.contains(pattern) {
            if let Some(p) = prefix {
                sys::write(sys::STDOUT, p);
                sys::write(sys::STDOUT, b":");
            }
            let out = alloc::format!("{}\r\n", line);
            sys::write(sys::STDOUT, out.as_bytes());
        }
    }
}

fn read_fd(fd: i64) -> Vec<u8> {
    let mut data = Vec::new();
    let mut buf = [0u8; 4096];

    loop {
        let n = sys::read(fd, &mut buf);

        if n <= 0 {
            break;
        }

        data.extend_from_slice(&buf[..n as usize]);
    }
    data
}

fn grep(pattern: &str, file: &[u8], prefix: bool) -> bool {
    let mut path = Vec::from(file);
    path.push(0);

    let fd = sys::open(&path, 0, 0);

    if fd < 0 {
        sys::write(sys::STDERR, b"grep: cannot open file\r\n");
        return false;
    }

    let data = read_fd(fd);
    sys::close(fd);

    grep_data(pattern, &data, if prefix { Some(file) } else { None });
    true
}

/// Read argv entry `i` as a NUL-terminated byte slice (mirrors `edit.rs`).
fn arg(argv: *const *const u8, i: usize) -> Option<&'static [u8]> {
    unsafe {
        let p = *argv.add(i);
        if p.is_null() {
            return None;
        }
        let mut len = 0;
        while *p.add(len) != 0 {
            len += 1;
        }
        Some(core::slice::from_raw_parts(p, len))
    }
}

#[no_mangle]
pub extern "C" fn rust_main(argc: usize, argv: *const *const u8) -> i32 {
    // argv[0] is the program name; the pattern and optional files follow.
    if argc < 2 {
        sys::write(sys::STDERR, b"usage: grep <pattern> [file...]\r\n");
        return 1;
    }

    let pattern = match arg(argv, 1) {
        Some(p) => match core::str::from_utf8(p) {
            Ok(s) => s,
            Err(_) => {
                sys::write(sys::STDERR, b"grep: pattern is not valid UTF-8\r\n");
                return 1;
            }
        },
        None => {
            sys::write(sys::STDERR, b"usage: grep <pattern> [file...]\r\n");
            return 1;
        }
    };

    // No file: filter stdin (so `ls | grep foo` works).
    if argc < 3 {
        let data = read_fd(sys::STDIN);
        grep_data(pattern, &data, None);
        return 0;
    }

    let multi = argc > 3;
    let mut status = 0;
    for i in 2..argc {
        match arg(argv, i) {
            Some(f) if !f.is_empty() => {
                if !grep(pattern, f, multi) {
                    status = 2;
                }
            }
            _ => {}
        }
    }
    status
}
