//! `wget` — download a URL over HTTP. MikroOS Ring-3 network client.
//!
//! Usage: wget [options] <url>
//!   -O <file>   write to <file> (`-` = stdout) instead of a name from the URL
//!   -q          quiet (no progress output)
//!   --no-follow do not follow redirects (wget follows by default)
//!   --no-check-certificate  https: skip certificate verification (insecure)
//!
//! https:// uses TLS 1.3 (mikro-tls) with certificate-chain, host-name and
//! validity checks against the embedded root store.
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
#[path = "../http.rs"]
mod http;
#[path = "../tls.rs"]
mod tls;

use alloc::string::String;
use alloc::vec::Vec;
use http::{Method, Request, Url};
use util::{ip_str, outln};

fn info(quiet: bool, s: &str) {
    if !quiet {
        sys::write(sys::STDERR, s.as_bytes());
        sys::write(sys::STDERR, b"\r\n");
    }
}

#[no_mangle]
pub extern "C" fn rust_main(argc: usize, argv: *const *const u8) -> i32 {
    let args = util::argv_rest(argc, argv);
    if args.is_empty() {
        outln("Usage: wget [-q] [--no-follow] [--no-check-certificate] [-O file] <url>");
        return 1;
    }

    let mut quiet = false;
    let mut follow = true;
    let mut out_file: Option<&[u8]> = None;
    let mut url_arg: Option<&[u8]> = None;

    let mut i = 0;
    while i < args.len() {
        match args[i] {
            b"-q" | b"--quiet" => quiet = true,
            b"--no-follow" => follow = false,
            b"--no-check-certificate" => http::set_insecure(true),
            b"-O" | b"--output-document" => {
                i += 1;
                out_file = args.get(i).copied();
            }
            a if a.starts_with(b"-") && a.len() > 1 => {
                info(false, "wget: unknown option (ignored)");
            }
            a => url_arg = Some(a),
        }
        i += 1;
    }

    let url = match url_arg.and_then(http::parse_url) {
        Some(u) => u,
        None => {
            outln("wget: missing or malformed URL");
            return 1;
        }
    };

    info(quiet, &{
        let mut s = String::from("--  ");
        s.push_str(&http::url_to_string(&url));
        s
    });

    let report = |ip: [u8; 4], port: u16, u: &Url| {
        info(quiet, &{
            let mut s = String::from("Connecting to ");
            s.push_str(&String::from_utf8_lossy(&u.host));
            s.push_str(" (");
            s.push_str(&ip_str(ip));
            s.push_str(")|:");
            s.push_str(&util::u64_str(port as u64));
            s.push_str("... connected.");
            s
        });
    };

    let req = Request {
        method: Method::Get,
        url: url.clone(),
        headers: Vec::new(),
        body: None,
    };

    let resp = match http::request_follow(req, if follow { 10 } else { 0 }, report) {
        Ok(r) => r,
        Err(e) => {
            info(false, &{
                let mut s = String::from("wget: ");
                s.push_str(&e.message());
                s
            });
            return 1;
        }
    };

    if url.https {
        if let Some(t) = http::last_tls_summary() {
            info(quiet, &t);
        }
    }

    info(quiet, &{
        let mut s = String::from("HTTP request sent, awaiting response... ");
        s.push_str(&util::u64_str(resp.status as u64));
        s.push(' ');
        s.push_str(&String::from_utf8_lossy(&resp.reason));
        s
    });

    if resp.status >= 400 {
        info(false, "wget: server returned an error status");
        return 1;
    }

    // Output to stdout?
    if out_file == Some(b"-") {
        sys::write(sys::STDOUT, &resp.body);
        return 0;
    }

    let name = match out_file {
        Some(f) => f.to_vec(),
        None => filename_from_url(&url),
    };
    info(quiet, &{
        let mut s = String::from("Saving to: '");
        s.push_str(&String::from_utf8_lossy(&name));
        s.push('\'');
        s
    });

    if !write_file(&name, &resp.body) {
        info(false, "wget: cannot write output file");
        return 1;
    }

    info(quiet, &{
        let mut s = String::from("'");
        s.push_str(&String::from_utf8_lossy(&name));
        s.push_str("' saved [");
        s.push_str(&util::u64_str(resp.body.len() as u64));
        s.push(']');
        s
    });
    0
}

fn filename_from_url(url: &Url) -> Vec<u8> {
    let base = url
        .path
        .iter()
        .rposition(|&c| c == b'/')
        .map(|p| &url.path[p + 1..])
        .unwrap_or(&url.path);
    if base.is_empty() {
        b"index.html".to_vec()
    } else {
        base.to_vec()
    }
}

fn write_file(name: &[u8], data: &[u8]) -> bool {
    let p = util::cstr(name);
    let fd = sys::open(&p, sys::O_WRONLY | sys::O_CREAT | sys::O_TRUNC, 0o644);
    if fd < 0 {
        return false;
    }
    let mut off = 0usize;
    while off < data.len() {
        let n = sys::write(fd, &data[off..]);
        if n <= 0 {
            sys::close(fd);
            return false;
        }
        off += n as usize;
    }
    sys::close(fd);
    true
}
