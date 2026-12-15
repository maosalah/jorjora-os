use super::*;

/// Single ICMP probe: `pingone <host> [seq]`. Prints exactly one result line
/// with a SHORT timeout and no header/stats. Used by the GUI terminal to drive a
/// ping loop one probe at a time, so each syscall is brief (the kernel can't be
/// preempted mid-syscall) and results stream live instead of blocking for the
/// whole run.
pub(super) fn cmd_pingone(args: &[&str]) {
    use crate::drivers::network::resolve_host;
    let host = match args.first() {
        Some(h) => *h,
        None => { print_error("pingone: missing host"); return; }
    };
    let seq: u16 = args.get(1).and_then(|s| s.parse().ok()).unwrap_or(1);
    let ip = match resolve_host(host) {
        Some(ip) => ip,
        None => { println!("ping: {}: name resolution failed", host); return; }
    };
    // ~0.33s cap (6 ticks @ 18 Hz) so an unanswered probe only blips the system.
    match crate::drivers::network::ping_once(ip, seq, crate::kernel::interrupts::ms_to_ticks(500)) {
        Ok(rtt_ms) => {
            if rtt_ms == 0 {
                println!("64 bytes from {}: icmp_seq={} ttl=64 time<1 ms", ip.to_string(), seq);
            } else {
                println!("64 bytes from {}: icmp_seq={} ttl=64 time={} ms", ip.to_string(), seq, rtt_ms);
            }
        }
        Err(e) => println!("icmp_seq={}: {}", seq, e),
    }
}

/// Run `f` with interrupts enabled and the shell marked busy (the timer keeps
/// ticking and Ctrl-C is routed), the same dance the blocking net syscalls do
/// for the kernel shell.
fn with_net_wait<T>(f: impl FnOnce() -> T) -> T {
    let prev = crate::shell::set_command_active(true);
    let were = x86_64::instructions::interrupts::are_enabled();
    x86_64::instructions::interrupts::enable();
    let r = f();
    if !were {
        x86_64::instructions::interrupts::disable();
    }
    crate::shell::set_command_active(prev);
    r
}

/// Print received bytes (control characters other than tab/newline shown as '.').
fn nc_print(data: &[u8]) {
    for &b in data {
        let c = if b == b'\n' || b == b'\t' || (0x20..0x7f).contains(&b) { b as char } else if b == b'\r' { continue } else { '.' };
        print!("{}", c);
    }
}

/// Netcat over the real kernel stack (TCP listen/accept/connect, UDP bind).
///   nc -l <port>        accept ONE TCP connection, print what it sends until
///                       EOF or Ctrl-C (`-k`: keep accepting)
///   nc -u -l <port>     print UDP datagrams arriving on <port> until Ctrl-C
///   nc <host> <port>    connect (TCP), send `-e <text>` if given, print the
///                       reply until EOF / Ctrl-C
/// For an interactive relay (stdin <-> socket) use the Ring-3 /System/bin/nc.
pub(super) fn cmd_nc(args: &[&str]) {
    use crate::drivers::network::{self as net, tcp, IpAddr, Ipv4Address, SockErr, SocketType, NETWORK};

    if args.is_empty() {
        println!("Usage: nc [-u] [-k] -l <port>      listen (TCP: accept one connection)");
        println!("       nc [-e <text>] <host> <port>  connect over TCP and print the reply");
        println!("  (interactive relay: /System/bin/nc)");
        return;
    }

    let mut udp = false;
    let mut listen = false;
    let mut keep = false;
    let mut send_text: Option<String> = None;
    let mut host_arg: Option<&str> = None;
    let mut port_arg: Option<u16> = None;
    let mut i = 0;
    while i < args.len() {
        match args[i] {
            "-u" | "--udp" => udp = true,
            "-l" | "--listen" => listen = true,
            "-k" => keep = true,
            "-e" => {
                i += 1;
                send_text = args.get(i).map(|t| alloc::format!("{}\n", t));
            }
            a => {
                if listen && port_arg.is_none() && a.parse::<u16>().is_ok() {
                    port_arg = a.parse().ok();
                } else if host_arg.is_none() && !listen {
                    host_arg = Some(a);
                } else if port_arg.is_none() {
                    port_arg = a.parse().ok();
                }
            }
        }
        i += 1;
    }
    let port = match port_arg {
        Some(p) if p != 0 => p,
        _ => {
            print_error("nc: missing or invalid port");
            return;
        }
    };
    let new_sock = |ty: SocketType| -> u32 {
        let mut n = NETWORK.lock();
        let id = n.create_socket(ty);
        if let Some(s) = n.get_socket_mut(id) {
            s.local = IpAddr::V4(Ipv4Address::ZERO);
            s.remote = IpAddr::V4(Ipv4Address::ZERO);
        }
        id
    };

    if listen {
        let id = new_sock(if udp { SocketType::Udp } else { SocketType::Tcp });
        if let Err(e) = net::sock_bind(id, IpAddr::V4(Ipv4Address::ZERO), port) {
            net::close_socket(id);
            print_error(&alloc::format!("nc: bind to port {} failed: {:?}", port, e));
            return;
        }
        if udp {
            print_info(&alloc::format!("Listening on 0.0.0.0:{} (UDP) - Ctrl-C to stop", port));
            with_net_wait(|| loop {
                net::net_poll();
                match net::udp_recv_from(id, false) {
                    Ok((d, from, fport)) => {
                        println!("[{}:{}] {} bytes", from.to_string(), fport, d.len());
                        nc_print(&d);
                        println!();
                    }
                    Err(SockErr::Again) => {}
                    Err(_) => {}
                }
                if crate::shell::interrupt_requested() {
                    break;
                }
                core::hint::spin_loop();
            });
            net::close_socket(id);
            return;
        }
        if let Err(e) = tcp::tcp_listen(id, 4) {
            net::close_socket(id);
            print_error(&alloc::format!("nc: listen failed: {:?}", e));
            return;
        }
        print_info(&alloc::format!("Listening on 0.0.0.0:{} (TCP) - Ctrl-C to stop", port));
        with_net_wait(|| 'accept: loop {
            // Wait for a connection.
            let conn = loop {
                net::net_poll();
                match tcp::tcp_accept(id) {
                    Ok(Some(c)) => break Some(c),
                    Ok(None) => {}
                    Err(_) => break None,
                }
                if crate::shell::interrupt_requested() {
                    break None;
                }
                core::hint::spin_loop();
            };
            let Some((c, peer, pport)) = conn else { break 'accept };
            print_success(&alloc::format!("Connection from {}:{}", peer.to_string(), pport));
            let mut total = 0usize;
            loop {
                net::net_poll();
                match tcp::tcp_read(c, 4096) {
                    Ok(d) if d.is_empty() => break,
                    Ok(d) => {
                        total += d.len();
                        nc_print(&d);
                    }
                    Err(SockErr::Again) => {}
                    Err(_) => break,
                }
                if crate::shell::interrupt_requested() {
                    break;
                }
                core::hint::spin_loop();
            }
            println!();
            print_info(&alloc::format!("Connection closed ({} bytes received)", total));
            tcp::tcp_abandon(c);
            if !keep || crate::shell::interrupt_requested() {
                break 'accept;
            }
        });
        tcp::tcp_abandon(id);
        return;
    }

    if udp {
        print_error("nc: UDP client mode is not supported here; use /System/bin/nc");
        return;
    }
    let host = match host_arg {
        Some(h) => h,
        None => {
            print_error("nc: missing host");
            return;
        }
    };
    let ip = match net::resolve_host(host) {
        Some(ip) => ip,
        None => {
            print_error(&alloc::format!("nc: {}: Name or service not known", host));
            return;
        }
    };
    let id = new_sock(SocketType::Tcp);
    print_info(&alloc::format!("Connecting to {} ({}) port {}...", host, ip.to_string(), port));
    let res = with_net_wait(|| {
        let start = crate::kernel::interrupts::get_ticks();
        loop {
            net::net_poll();
            match tcp::tcp_connect_step(id, IpAddr::V4(ip), port) {
                Ok(true) => return Ok(()),
                Ok(false) => {}
                Err(e) => return Err(alloc::format!("{:?}", e)),
            }
            if crate::shell::interrupt_requested() {
                return Err(String::from("interrupted"));
            }
            if crate::kernel::interrupts::get_ticks().wrapping_sub(start) > crate::kernel::interrupts::ms_to_ticks(15_000) {
                return Err(String::from("timed out"));
            }
            core::hint::spin_loop();
        }
    });
    if let Err(e) = res {
        net::close_socket(id);
        print_error(&alloc::format!("nc: connect failed: {}", e));
        return;
    }
    print_success("Connected");
    with_net_wait(|| {
        if let Some(t) = send_text.as_ref() {
            let mut off = 0;
            let b = t.as_bytes();
            while off < b.len() {
                net::net_poll();
                match tcp::tcp_write(id, &b[off..]) {
                    Ok(n) => off += n,
                    Err(SockErr::Again) => {}
                    Err(_) => break,
                }
                if crate::shell::interrupt_requested() {
                    return;
                }
            }
            let _ = tcp::tcp_shutdown(id, 2);
        }
        let start = crate::kernel::interrupts::get_ticks();
        loop {
            net::net_poll();
            match tcp::tcp_read(id, 4096) {
                Ok(d) if d.is_empty() => break,
                Ok(d) => nc_print(&d),
                Err(SockErr::Again) => {}
                Err(_) => break,
            }
            if crate::shell::interrupt_requested()
                || (send_text.is_none()
                    && crate::kernel::interrupts::get_ticks().wrapping_sub(start) > crate::kernel::interrupts::ms_to_ticks(30_000))
            {
                break;
            }
            core::hint::spin_loop();
        }
    });
    println!();
    tcp::tcp_abandon(id);
}

/// HTTP GET (wget / curl)
pub(super) fn cmd_wget(args: &[&str]) {
    use crate::drivers::network::resolve_host;

    if args.is_empty() {
        println!("Usage: wget <url>");
        println!("       curl <url>");
        println!("Examples:");
        println!("  wget http://example.com/");
        println!("  curl http://10.0.2.2/api");
        return;
    }

    let url = args[0];

    // Parse URL: http://host[:port]/path
    let (scheme, rest) = if let Some(r) = url.strip_prefix("http://") { ("http", r) }
        else if let Some(r) = url.strip_prefix("https://") { ("https", r) }
        else { ("http", url) };

    let (hostport, path) = if let Some(pos) = rest.find('/') {
        (&rest[..pos], &rest[pos..])
    } else {
        (rest, "/")
    };

    let (host, port) = if let Some(pos) = hostport.find(':') {
        let p: u16 = hostport[pos+1..].parse().unwrap_or(80);
        (&hostport[..pos], p)
    } else {
        (hostport, if scheme == "https" { 443u16 } else { 80u16 })
    };

    let ip = match resolve_host(host) {
        Some(ip) => ip,
        None => { print_error(&alloc::format!("wget: {}: Name or service not known", host)); return; }
    };

    let _ = (scheme, path, port);
    println!("--  {}", url);
    println!("Resolving {} ({})...", host, ip.to_string());
    // The real network layer currently implements link-layer + ARP + ICMP only.
    // A TCP stack and HTTP client are not implemented yet, so rather than
    // fabricate a response we report the truth.
    print_error("wget: HTTP/TCP transport not implemented yet (link layer is ARP/ICMP only)");
}

// ============================================================
// ELF/Execution Commands
// ============================================================


