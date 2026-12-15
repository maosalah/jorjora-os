//! `hexdump` (alias `xxd`) — hex + ASCII dump of a file. MikroOS coreutil.
//!
//! Usage: `hexdump <file>`. Classic 16-bytes-per-line layout:
//!   00000000  7f 45 4c 46 02 01 01 00  ...  |.ELF....|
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

const HEX: &[u8; 16] = b"0123456789abcdef";

fn push_hex8(s: &mut alloc::string::String, mut n: u64) {
    let mut buf = [b'0'; 8];
    let mut i = 8;
    while i > 0 && n > 0 {
        i -= 1;
        buf[i] = HEX[(n & 0xf) as usize];
        n >>= 4;
    }
    s.push_str(core::str::from_utf8(&buf).unwrap_or("00000000"));
}

#[no_mangle]
pub extern "C" fn rust_main(argc: usize, argv: *const *const u8) -> i32 {
    let args = util::argv_rest(argc, argv);
    let Some(path) = args.first() else {
        util::errln2("hexdump", "usage: hexdump <file>");
        return 1;
    };

    let data = match util::read_file(path) {
        Ok(d) => d,
        Err(_) => {
            util::errln2("hexdump", "cannot read file");
            return 1;
        }
    };

    let mut line = alloc::string::String::new();
    for (off, chunk) in data.chunks(16).enumerate() {
        line.clear();
        push_hex8(&mut line, (off * 16) as u64);
        line.push_str("  ");
        for i in 0..16 {
            if i == 8 {
                line.push(' ');
            }
            if let Some(b) = chunk.get(i) {
                line.push(HEX[(b >> 4) as usize] as char);
                line.push(HEX[(b & 0xf) as usize] as char);
            } else {
                line.push_str("  ");
            }
            line.push(' ');
        }
        line.push_str(" |");
        for &b in chunk {
            line.push(if (0x20..0x7f).contains(&b) { b as char } else { '.' });
        }
        line.push_str("|\r\n");
        util::out(&line);
    }
    0
}
