//! `nc` — minimal netcat: TCP client and single-connection server over IPv4
//! or IPv6. Ring-3 MikroOS network util.
//!
//!   nc -l 7777                 listen (IPv4 any), accept one connection
//!   nc -l -6 7777              listen on IPv6 (::)
//!   nc 127.0.0.1 7777          connect
//!   nc ::1 7777 / nc -6 host 80
//!   nc -u host 53 / nc -u -l 9999   UDP (sendto/recvfrom; a UDP listener
//!                              answers whoever sent the first datagram)
//!   nc -U /tmp/sock / nc -l -U /tmp/sock   AF_UNIX stream socket
//!
//! Relays stdin → socket and socket → stdout until the peer closes or Ctrl-C.
//! At a terminal, input is line-edited and echoed locally and each line is sent
//! with a trailing '\n'; a piped stdin is forwarded raw and its EOF half-closes
//! the connection (FIN), after which nc keeps printing until the peer closes.
//! From the host (QEMU `hostfwd=tcp::5555-:5555`): `nc -l 5555` in the guest,
//! then `nc localhost 5555` on the host.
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

use alloc::string::String;
use alloc::vec::Vec;
use util::{ip_str, outb, u64_str};

fn usage() {
    util::err("usage: nc [-4|-6] [-u] [-v] <host> <port>\r\n");
    util::err("       nc -l [-4|-6] [-u] [-v] [-k] <port>\r\n");
    util::err("       nc [-l] -U <path>          (AF_UNIX stream)\r\n");
}

fn addr_str(sa: &sys::SockAddr) -> String {
    if sa.is_v6() {
        let mut b = [0u8; 40];
        let n = sys::fmt_ipv6(&sa.addr, &mut b);
        String::from(core::str::from_utf8(&b[..n]).unwrap_or("?"))
    } else {
        ip_str(sa.ip4())
    }
}

fn info(verbose: bool, msg: &str) {
    if verbose {
        util::err(msg);
        util::err("\r\n");
    }
}

fn stdin_is_tty() -> bool {
    let mut st = sys::Stat::zeroed();
    sys::fstat(sys::STDIN, &mut st) == -9
}

fn interrupted() -> bool {
    sys::sig_pending() & ((1 << sys::SIGINT) | (1 << sys::SIGTERM) | (1 << sys::SIGHUP)) != 0
}

/// Send all of `data` (the socket is non-blocking: wait out EAGAIN).
fn send_all(fd: i64, mut data: &[u8]) -> bool {
    while !data.is_empty() {
        let r = sys::send(fd, data);
        if r > 0 {
            data = &data[r as usize..];
        } else if r == -11 {
            sys::sleep(1);
        } else {
            return false;
        }
    }
    true
}

/// Relay until the peer closes, an error, or Ctrl-C. Returns the exit code.
fn relay(fd: i64, verbose: bool) -> i32 {
    sys::sock_set_nonblocking(fd, true);
    let tty = stdin_is_tty();
    let mut line: Vec<u8> = Vec::new();
    let mut stdin_open = true;
    let mut buf = [0u8; 2048];
    loop {
        if interrupted() {
            info(verbose, "nc: interrupted");
            return 130;
        }
        let mut busy = false;
        if stdin_open {
            let n = sys::read(sys::STDIN, &mut buf);
            if n > 0 {
                busy = true;
                let data = &buf[..n as usize];
                if tty {
                    for &b in data {
                        match b {
                            3 | 4 if line.is_empty() || b == 3 => {
                                // Ctrl-C quits; Ctrl-D on an empty line half-closes.
                                if b == 3 {
                                    outb(b"^C\r\n");
                                    return 130;
                                }
                                outb(b"^D\r\n");
                                sys::sock_shutdown(fd, sys::SHUT_WR);
                                stdin_open = false;
                                break;
                            }
                            b'\r' | b'\n' => {
                                outb(b"\r\n");
                                line.push(b'\n');
                                if !send_all(fd, &line) {
                                    util::err("nc: send failed\r\n");
                                    return 1;
                                }
                                line.clear();
                            }
                            8 | 127 => {
                                if line.pop().is_some() {
                                    outb(b"\x08 \x08");
                                }
                            }
                            0x1b => {} // ignore escape sequences' lead byte
                            b if b >= 0x20 => {
                                line.push(b);
                                outb(&[b]);
                            }
                            _ => {}
                        }
                    }
                } else if !send_all(fd, data) {
                    util::err("nc: send failed\r\n");
                    return 1;
                }
            } else if n == 0 {
                // EOF on a pipe / file: half-close, keep reading the reply.
                sys::sock_shutdown(fd, sys::SHUT_WR);
                stdin_open = false;
            }
        }
        let r = sys::recv(fd, &mut buf);
        if r > 0 {
            busy = true;
            if tty {
                // Terminal output wants CRLF.
                for chunk in buf[..r as usize].split_inclusive(|&c| c == b'\n') {
                    if chunk.ends_with(b"\n") && !chunk.ends_with(b"\r\n") {
                        outb(&chunk[..chunk.len() - 1]);
                        outb(b"\r\n");
                    } else {
                        outb(chunk);
                    }
                }
            } else {
                outb(&buf[..r as usize]);
            }
        } else if r == 0 {
            info(verbose, "nc: connection closed by peer");
            return 0;
        } else if r != -11 {
            util::err(match r {
                -104 => "nc: connection reset by peer\r\n",
                -110 => "nc: connection timed out\r\n",
                -111 => "nc: connection refused (ICMP port unreachable)\r\n",
                -113 => "nc: no route to host (ICMP unreachable)\r\n",
                _ => "nc: receive error\r\n",
            });
            return 1;
        }
        if !busy {
            sys::sleep(1);
        }
    }
}

#[no_mangle]
pub extern "C" fn rust_main(argc: usize, argv: *const *const u8) -> i32 {
    let args = util::argv_rest(argc, argv);
    let mut listen = false;
    let mut keep = false;
    let mut verbose = false;
    let mut fam: u64 = 0; // 0 = by address, AF_INET or AF_INET6
    let mut udp = false;
    let mut unix = false;
    let mut pos: Vec<&[u8]> = Vec::new();
    for a in args.iter() {
        match *a {
            b"-l" => listen = true,
            b"-u" => udp = true,
            b"-U" => unix = true,
            b"-lu" | b"-ul" => {
                listen = true;
                udp = true;
            }
            b"-lU" | b"-Ul" => {
                listen = true;
                unix = true;
            }
            b"-k" => keep = true,
            b"-v" => verbose = true,
            b"-4" => fam = sys::AF_INET,
            b"-6" => fam = sys::AF_INET6,
            b"-h" | b"--help" => {
                usage();
                return 0;
            }
            b"-lv" | b"-vl" => {
                listen = true;
                verbose = true;
            }
            x => pos.push(x),
        }
    }

    if unix {
        return unix_main(listen, keep, verbose, &pos);
    }
    if udp {
        return udp_main(listen, fam, verbose, &pos);
    }
    if listen {
        let Some(port) = pos.last().and_then(|p| util::parse_usize(p)).filter(|&p| p > 0 && p < 65536) else {
            usage();
            return 1;
        };
        let v6 = fam == sys::AF_INET6;
        let fd = sys::socket(if v6 { sys::AF_INET6 } else { sys::AF_INET }, sys::SOCK_STREAM, 0);
        if fd < 0 {
            util::err("nc: socket failed\r\n");
            return 1;
        }
        let local = if v6 { sys::SockAddr::v6([0; 16], port as u16) } else { sys::SockAddr::v4([0; 4], port as u16) };
        sys::sock_setopt(fd, sys::SOL_SOCKET, sys::SO_REUSEADDR, 1);
        let r = sys::sock_bind_addr(fd, &local);
        if r < 0 {
            util::err(if r == -16 { "nc: address already in use\r\n" } else { "nc: bind failed\r\n" });
            return 1;
        }
        if sys::sock_listen(fd, 4) < 0 {
            util::err("nc: listen failed\r\n");
            return 1;
        }
        info(verbose, &alloc::format!("nc: listening on {} port {}", if v6 { "::" } else { "0.0.0.0" }, port));
        sys::sock_set_nonblocking(fd, true);
        loop {
            let mut peer = sys::SockAddr::zeroed();
            let c = loop {
                if interrupted() {
                    sys::close(fd);
                    return 130;
                }
                let c = sys::sock_accept(fd, Some(&mut peer));
                if c == -11 {
                    sys::sleep(2);
                    continue;
                }
                break c;
            };
            if c < 0 {
                util::err("nc: accept failed\r\n");
                sys::close(fd);
                return 1;
            }
            util::err(&alloc::format!("Connection from {} port {}\r\n", addr_str(&peer), peer.port));
            let code = relay(c, verbose);
            sys::close(c);
            if !keep || code == 130 {
                sys::close(fd);
                return code;
            }
        }
    }

    if pos.len() != 2 {
        usage();
        return 1;
    }
    let host = pos[0];
    let Some(port) = util::parse_usize(pos[1]).filter(|&p| p > 0 && p < 65536) else {
        usage();
        return 1;
    };
    let mut dst = sys::SockAddr::zeroed();
    if let Some(a) = sys::parse_ipv6(host) {
        dst = sys::SockAddr::v6(a, 0);
    } else if let Some(a) = util::parse_ip(host) {
        dst = sys::SockAddr::v4(a, 0);
    } else {
        let host_c = util::cstr(host);
        // Default to IPv4 (A) for names; -6 asks for AAAA.
        let want = if fam == 0 { sys::AF_INET } else { fam };
        if sys::resolve_addr(&host_c, want, &mut dst) < 0 {
            util::err("nc: ");
            sys::write(sys::STDERR, host);
            sys::write(sys::STDERR, b": Name or service not known\r\n");
            return 1;
        }
    }
    dst.port = port as u16;
    let v6 = dst.is_v6();
    let fd = sys::socket(if v6 { sys::AF_INET6 } else { sys::AF_INET }, sys::SOCK_STREAM, 0);
    if fd < 0 {
        util::err("nc: socket failed\r\n");
        return 1;
    }
    let r = sys::sock_connect_addr(fd, &dst);
    if r < 0 {
        util::err(&alloc::format!(
            "nc: connect to {} port {} failed: {}\r\n",
            addr_str(&dst),
            port,
            match r {
                -111 => "Connection refused",
                -110 => "Connection timed out",
                -101 => "Network is unreachable",
                _ => "error",
            }
        ));
        sys::close(fd);
        return 1;
    }
    info(verbose, &alloc::format!("nc: connected to {} port {}", addr_str(&dst), u64_str(port as u64)));
    let code = relay(fd, verbose);
    sys::close(fd);
    code
}

/// Resolve `host` (literal or name) into a `SockAddr` with `port`.
fn resolve(host: &[u8], port: u16, fam: u64) -> Option<sys::SockAddr> {
    let mut dst = sys::SockAddr::zeroed();
    if let Some(a) = sys::parse_ipv6(host) {
        dst = sys::SockAddr::v6(a, 0);
    } else if let Some(a) = util::parse_ip(host) {
        dst = sys::SockAddr::v4(a, 0);
    } else {
        let host_c = util::cstr(host);
        let want = if fam == 0 { sys::AF_INET } else { fam };
        if sys::resolve_addr(&host_c, want, &mut dst) < 0 {
            return None;
        }
    }
    dst.port = port;
    Some(dst)
}

/// `nc -u`: UDP. Client: connect the socket to the peer and relay. Server:
/// bind, wait for the first datagram (recvfrom), print it, connect back to
/// its sender and relay.
fn udp_main(listen: bool, fam: u64, verbose: bool, pos: &[&[u8]]) -> i32 {
    if listen {
        let Some(port) = pos.last().and_then(|p| util::parse_usize(p)).filter(|&p| p > 0 && p < 65536) else {
            usage();
            return 1;
        };
        let v6 = fam == sys::AF_INET6;
        let fd = sys::socket(if v6 { sys::AF_INET6 } else { sys::AF_INET }, sys::SOCK_DGRAM, 0);
        if fd < 0 {
            util::err("nc: socket failed\r\n");
            return 1;
        }
        let local = if v6 { sys::SockAddr::v6([0; 16], port as u16) } else { sys::SockAddr::v4([0; 4], port as u16) };
        if sys::sock_bind_addr(fd, &local) < 0 {
            util::err("nc: bind failed\r\n");
            return 1;
        }
        info(verbose, &alloc::format!("nc: listening on UDP port {}", port));
        sys::sock_set_recv_timeout(fd, 500);
        let mut buf = [0u8; 2048];
        let mut from = sys::SockAddr::zeroed();
        let n = loop {
            if interrupted() {
                sys::close(fd);
                return 130;
            }
            let n = sys::sock_recvfrom(fd, &mut buf, 0, Some(&mut from));
            if n == -11 {
                continue;
            }
            break n;
        };
        if n < 0 {
            util::err("nc: receive error\r\n");
            return 1;
        }
        util::err(&alloc::format!("Datagram from {} port {}\r\n", addr_str(&from), from.port));
        outb(&buf[..n as usize]);
        sys::sock_connect_addr(fd, &from);
        let code = relay(fd, verbose);
        sys::close(fd);
        return code;
    }
    if pos.len() != 2 {
        usage();
        return 1;
    }
    let Some(port) = util::parse_usize(pos[1]).filter(|&p| p > 0 && p < 65536) else {
        usage();
        return 1;
    };
    let Some(dst) = resolve(pos[0], port as u16, fam) else {
        util::err("nc: name or service not known\r\n");
        return 1;
    };
    let fd = sys::socket(if dst.is_v6() { sys::AF_INET6 } else { sys::AF_INET }, sys::SOCK_DGRAM, 0);
    if fd < 0 || sys::sock_connect_addr(fd, &dst) < 0 {
        util::err("nc: cannot open UDP socket\r\n");
        return 1;
    }
    let code = relay(fd, verbose);
    sys::close(fd);
    code
}

/// `nc -U`: AF_UNIX stream client / (`-l`) server.
fn unix_main(listen: bool, keep: bool, verbose: bool, pos: &[&[u8]]) -> i32 {
    let Some(path) = pos.last().copied() else {
        usage();
        return 1;
    };
    let fd = sys::socket(sys::AF_UNIX, sys::SOCK_STREAM, 0);
    if fd < 0 {
        util::err("nc: socket failed\r\n");
        return 1;
    }
    if !listen {
        let r = sys::unix_connect(fd, path);
        if r < 0 {
            util::err(if r == -111 { "nc: connection refused\r\n" } else { "nc: connect failed\r\n" });
            return 1;
        }
        let code = relay(fd, verbose);
        sys::close(fd);
        return code;
    }
    let r = sys::unix_bind(fd, path);
    if r < 0 {
        util::err(if r == -16 { "nc: address already in use\r\n" } else { "nc: bind failed\r\n" });
        return 1;
    }
    if sys::sock_listen(fd, 4) < 0 {
        util::err("nc: listen failed\r\n");
        return 1;
    }
    info(verbose, "nc: listening (AF_UNIX)");
    sys::sock_set_nonblocking(fd, true);
    loop {
        let c = loop {
            if interrupted() {
                sys::close(fd);
                return 130;
            }
            // Wait for a connection with poll (no busy loop).
            let mut p = [sys::PollFd { fd: fd as i32, events: sys::POLLIN, revents: 0 }];
            sys::poll(&mut p, 500);
            let c = sys::sock_accept(fd, None);
            if c == -11 {
                continue;
            }
            break c;
        };
        if c < 0 {
            util::err("nc: accept failed\r\n");
            sys::close(fd);
            return 1;
        }
        info(verbose, "nc: connection accepted");
        let code = relay(c, verbose);
        sys::close(c);
        if !keep || code == 130 {
            sys::close(fd);
            return code;
        }
    }
}
