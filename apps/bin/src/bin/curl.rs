//! `curl` — transfer a URL over HTTP. MikroOS Ring-3 network client.
//!
//! Usage: curl [options] <url>
//!   -I              fetch headers only (HEAD)
//!   -i              include response headers in the output
//!   -o <file>       write body to <file> instead of stdout
//!   -O              write body to a file named from the URL
//!   -L              follow redirects
//!   -s              silent (suppress the progress line on stderr)
//!   -v              verbose (print connection details on stderr)
//!   -H <header>     add a request header (repeatable)
//!   -d <data>       send <data> as a POST body
//!   -u <user[:pw]>  HTTP Basic auth; with no `:pw`, the password is read from
//!                   the keychain (service = host)
//!   --keychain      use whatever credential the keychain holds for the host
//!   -k              https: skip certificate verification (insecure)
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
#[path = "../keychain.rs"]
mod keychain;

use alloc::string::String;
use alloc::vec::Vec;
use http::{Method, Request, Url};
use util::{ip_str, out, outln};

fn eprintln(s: &str) {
    sys::write(sys::STDERR, s.as_bytes());
    sys::write(sys::STDERR, b"\r\n");
}

fn usage() {
    outln("Usage: curl [-IiLsvOk] [-o file] [-H header] [-d data] [-u user[:pw]] <url>");
}

#[no_mangle]
pub extern "C" fn rust_main(argc: usize, argv: *const *const u8) -> i32 {
    let args = util::argv_rest(argc, argv);
    if args.is_empty() {
        usage();
        return 1;
    }

    let mut head = false;
    let mut include = false;
    let mut follow = false;
    let mut silent = false;
    let mut verbose = false;
    let mut out_file: Option<&[u8]> = None;
    let mut out_from_url = false;
    let mut extra: Vec<Vec<u8>> = Vec::new();
    let mut post_data: Option<&[u8]> = None;
    let mut userpass: Option<&[u8]> = None;
    let mut use_keychain = false;
    let mut url_arg: Option<&[u8]> = None;

    let mut i = 0;
    while i < args.len() {
        match args[i] {
            b"-I" | b"--head" => head = true,
            b"-i" | b"--include" => include = true,
            b"-L" | b"--location" => follow = true,
            b"-s" | b"--silent" => silent = true,
            b"-v" | b"--verbose" => verbose = true,
            b"-O" | b"--remote-name" => out_from_url = true,
            b"--keychain" => use_keychain = true,
            b"-k" | b"--insecure" => http::set_insecure(true),
            b"-o" | b"--output" => {
                i += 1;
                out_file = args.get(i).copied();
            }
            b"-H" | b"--header" => {
                i += 1;
                if let Some(h) = args.get(i) {
                    extra.push(h.to_vec());
                }
            }
            b"-d" | b"--data" => {
                i += 1;
                post_data = args.get(i).copied();
            }
            b"-u" | b"--user" => {
                i += 1;
                userpass = args.get(i).copied();
            }
            a if a.starts_with(b"-") && a.len() > 1 => {
                eprintln("curl: unknown option");
            }
            a => url_arg = Some(a),
        }
        i += 1;
    }

    let url_arg = match url_arg {
        Some(u) => u,
        None => {
            usage();
            return 1;
        }
    };
    let url = match http::parse_url(url_arg) {
        Some(u) => u,
        None => {
            eprintln("curl: malformed URL");
            return 1;
        }
    };

    // Authorization: explicit -u, or keychain lookup.
    if let Some(h) = build_auth(&url, userpass, use_keychain) {
        extra.push(h);
    }
    if post_data.is_some() && !extra.iter().any(|h| http::eq_ascii_ci(&h[..h.len().min(13)], b"content-type:")) {
        extra.push(b"Content-Type: application/x-www-form-urlencoded".to_vec());
    }

    let method = if head {
        Method::Head
    } else if post_data.is_some() {
        Method::Post
    } else {
        Method::Get
    };

    let req = Request {
        method,
        url: url.clone(),
        headers: extra,
        body: post_data,
    };

    let report = |ip: [u8; 4], port: u16, u: &Url| {
        if verbose {
            let mut s = String::from("* Connecting to ");
            s.push_str(&String::from_utf8_lossy(&u.host));
            s.push_str(" (");
            s.push_str(&ip_str(ip));
            s.push_str(") port ");
            s.push_str(&util::u64_str(port as u64));
            eprintln(&s);
        } else if !silent {
            let mut s = String::from("  % Connecting to ");
            s.push_str(&ip_str(ip));
            s.push(':');
            s.push_str(&util::u64_str(port as u64));
            eprintln(&s);
        }
    };

    let resp = match http::request_follow(req, if follow { 10 } else { 0 }, report) {
        Ok(r) => r,
        Err(e) => {
            let mut s = String::from("curl: ");
            s.push_str(&e.message());
            eprintln(&s);
            return 1;
        }
    };

    if verbose && url.https {
        if let Some(t) = http::last_tls_summary() {
            let mut s = String::from("* ");
            s.push_str(&t);
            eprintln(&s);
        }
    }

    if verbose || head {
        // Echo the status + headers to stderr (verbose) — for -I they also go to
        // stdout below.
        if verbose {
            let mut s = String::from("< HTTP ");
            s.push_str(&util::u64_str(resp.status as u64));
            eprintln(&s);
        }
    }

    // Build the output: optional headers block + body.
    let mut payload: Vec<u8> = Vec::new();
    if include || head {
        payload.extend_from_slice(&resp.raw_headers);
        payload.extend_from_slice(b"\r\n\r\n");
    }
    payload.extend_from_slice(&resp.body);

    // Decide the sink.
    let target: Option<Vec<u8>> = if let Some(f) = out_file {
        Some(f.to_vec())
    } else if out_from_url {
        Some(filename_from_url(&url))
    } else {
        None
    };

    match target {
        Some(name) => {
            if write_file(&name, &payload) {
                if !silent {
                    let mut s = String::from("Saved ");
                    s.push_str(&util::u64_str(resp.body.len() as u64));
                    s.push_str(" bytes to ");
                    s.push_str(&String::from_utf8_lossy(&name));
                    outln(&s);
                }
            } else {
                eprintln("curl: cannot write output file");
                return 1;
            }
        }
        None => {
            sys::write(sys::STDOUT, &payload);
            if !payload.is_empty() && payload.last() != Some(&b'\n') {
                out("\r\n");
            }
        }
    }

    if resp.status >= 400 {
        return 1;
    }
    0
}

/// Build an `Authorization:` header from -u / keychain, if any.
fn build_auth(url: &Url, userpass: Option<&[u8]>, use_keychain: bool) -> Option<Vec<u8>> {
    if let Some(up) = userpass {
        if let Some(colon) = up.iter().position(|&c| c == b':') {
            // user:pass given directly.
            return Some(basic_header(&up[..colon], &up[colon + 1..]));
        }
        // user only → look up the password in the keychain.
        if let Some(e) = keychain::get(&url.host, up) {
            if e.kind == "token" {
                return Some(bearer_header(&e.secret));
            }
            return Some(basic_header(up, &e.secret));
        }
        // No stored secret: send an empty password (server will 401).
        return Some(basic_header(up, b""));
    }
    if use_keychain {
        if let Some(e) = keychain::first_for_service(&url.host) {
            if e.kind == "token" {
                return Some(bearer_header(&e.secret));
            }
            return Some(basic_header(&e.account, &e.secret));
        }
    }
    None
}

fn basic_header(user: &[u8], pass: &[u8]) -> Vec<u8> {
    let mut raw = Vec::with_capacity(user.len() + pass.len() + 1);
    raw.extend_from_slice(user);
    raw.push(b':');
    raw.extend_from_slice(pass);
    let mut h = b"Authorization: Basic ".to_vec();
    h.extend_from_slice(util::base64_encode(&raw).as_bytes());
    h
}

fn bearer_header(token: &[u8]) -> Vec<u8> {
    let mut h = b"Authorization: Bearer ".to_vec();
    h.extend_from_slice(token);
    h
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
