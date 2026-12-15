//! `readelf` — display an ELF file's header. MikroOS coreutil.
//!
//! Usage: `readelf <file>` (equivalent to `readelf -h`). Parses the ELF64 header
//! entirely in userland — no kernel ELF syscall needed.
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

fn u16le(d: &[u8], o: usize) -> u16 {
    (d[o] as u16) | ((d[o + 1] as u16) << 8)
}
fn u64le(d: &[u8], o: usize) -> u64 {
    let mut v = 0u64;
    for i in 0..8 {
        v |= (d[o + i] as u64) << (8 * i);
    }
    v
}
fn hex(mut n: u64) -> alloc::string::String {
    if n == 0 {
        return alloc::string::String::from("0x0");
    }
    let mut buf = [0u8; 16];
    let mut i = 16;
    while n > 0 {
        i -= 1;
        buf[i] = HEX[(n & 0xf) as usize];
        n >>= 4;
    }
    let mut s = alloc::string::String::from("0x");
    s.push_str(core::str::from_utf8(&buf[i..]).unwrap_or("0"));
    s
}

fn type_name(t: u16) -> &'static str {
    match t { 1 => "REL", 2 => "EXEC", 3 => "DYN (PIE)", 4 => "CORE", _ => "?" }
}
fn machine_name(m: u16) -> &'static str {
    match m { 0x3e => "x86-64", 0x03 => "x86", 0xb7 => "AArch64", _ => "?" }
}

#[no_mangle]
pub extern "C" fn rust_main(argc: usize, argv: *const *const u8) -> i32 {
    let args = util::argv_rest(argc, argv);
    // Accept and ignore a leading -h (header) flag for familiarity.
    let path = args.iter().find(|a| !a.is_empty() && a[0] != b'-');
    let Some(path) = path else {
        util::errln2("readelf", "usage: readelf <file>");
        return 1;
    };

    let d = match util::read_file(path) {
        Ok(d) => d,
        Err(_) => { util::errln2("readelf", "cannot read file"); return 1; }
    };
    if d.len() < 64 || &d[0..4] != b"\x7fELF" {
        util::errln2("readelf", "not an ELF file");
        return 1;
    }

    let class = if d[4] == 2 { "ELF64" } else if d[4] == 1 { "ELF32" } else { "?" };
    let endian = if d[5] == 1 { "little-endian" } else { "big-endian" };

    util::out("ELF Header:\r\n");
    util::out("  Class:    "); util::out(class); util::out("\r\n");
    util::out("  Data:     "); util::out(endian); util::out("\r\n");
    util::out("  Type:     "); util::out(type_name(u16le(&d, 16))); util::out("\r\n");
    util::out("  Machine:  "); util::out(machine_name(u16le(&d, 18))); util::out("\r\n");
    util::out("  Entry:    "); util::out(&hex(u64le(&d, 24))); util::out("\r\n");
    util::out("  PH offset:"); util::out(" "); util::out(&hex(u64le(&d, 32))); util::out("\r\n");
    util::out("  PH count: "); util::out(&util::u64_str(u16le(&d, 56) as u64)); util::out("\r\n");
    util::out("  SH count: "); util::out(&util::u64_str(u16le(&d, 60) as u64)); util::out("\r\n");
    0
}
