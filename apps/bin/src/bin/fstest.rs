//! `fstest` — exercises the Ring-3 filesystem server (`fsd`) end-to-end.
//!
//! Drives the full FS path the kernel forwards to `fsd`: create/write/read/stat/
//! readdir/unlink, **on-disk persistence** across reboot, a **large multi-block
//! file** (exercises extent allocation past any fixed cap), and a plaintext
//! **canary** file used by the host harness to confirm at-rest encryption (the
//! canary string must NOT appear in the raw disk image).
#![no_std]
#![no_main]
#![feature(alloc_error_handler)]

extern crate alloc;

use alloc::format;
use alloc::vec;

#[path = "../sys.rs"]
mod sys;
#[path = "../rt.rs"]
mod rt;

fn out(s: &[u8]) {
    sys::write(sys::STDOUT, s);
}

/// Write the whole buffer, looping over short writes (fsd serves <=512B/call).
fn write_all(fd: i64, data: &[u8]) -> bool {
    let mut off = 0;
    while off < data.len() {
        let w = sys::write(fd, &data[off..]);
        if w <= 0 {
            return false;
        }
        off += w as usize;
    }
    true
}

/// Read exactly `buf.len()` bytes, looping over short reads.
fn read_all(fd: i64, buf: &mut [u8]) -> bool {
    let mut off = 0;
    while off < buf.len() {
        let r = sys::read(fd, &mut buf[off..]);
        if r <= 0 {
            return false;
        }
        off += r as usize;
    }
    true
}

#[no_mangle]
pub extern "C" fn rust_main(_argc: usize, _argv: *const *const u8) -> i32 {
    out(b"\x1b[1;36m[fstest]\x1b[0m Ring-3 fsd checks:\n");
    let mut st = sys::Stat::zeroed();

    // ── persistence across reboot ────────────────────────────────────────────
    let pmark = b"/fsd/persist.txt\0";
    if sys::stat(pmark, &mut st) == 0 && st.size > 0 {
        let fd = sys::open(pmark, sys::O_RDONLY, 0);
        let mut buf = [0u8; 64];
        let n = if fd >= 0 { sys::read(fd, &mut buf) } else { 0 };
        if fd >= 0 {
            sys::close(fd);
        }
        out(b"  \x1b[1;32mPERSISTED across reboot\x1b[0m: persist.txt = \"");
        if n > 0 {
            out(&buf[..n as usize]);
        }
        out(b"\"\n");
    } else {
        let fd = sys::open(pmark, sys::O_WRONLY | sys::O_CREAT, 0o644);
        if fd >= 0 {
            sys::write(fd, b"written on a prior boot");
            sys::close(fd);
            out(b"  created /fsd/persist.txt (will survive reboot)\n");
        }
    }

    // ── small create/write/read round-trip ───────────────────────────────────
    let path = b"/fsd/hello.txt\0";
    let msg = b"Hello from the Ring-3 fsd!";
    let fd = sys::open(path, sys::O_WRONLY | sys::O_CREAT, 0o644);
    let w = if fd >= 0 { let x = sys::write(fd, msg); sys::close(fd); x } else { -1 };
    let fd = sys::open(path, sys::O_RDONLY, 0);
    let mut buf = [0u8; 64];
    let n = if fd >= 0 { let x = sys::read(fd, &mut buf); sys::close(fd); x } else { -1 };
    let small_ok = w == msg.len() as i64 && n == msg.len() as i64 && &buf[..msg.len()] == &msg[..];
    out(format!("  hello.txt write+read: {}\n", if small_ok { "OK" } else { "FAIL" }).as_bytes());

    // ── large multi-block file (extent allocation past the old 4 KiB cap) ─────
    const BIG: usize = 9000;
    let big_path = b"/fsd/big.bin\0";
    let mut src = vec![0u8; BIG];
    for i in 0..BIG {
        src[i] = (i % 251) as u8;
    }
    let fd = sys::open(big_path, sys::O_WRONLY | sys::O_CREAT, 0o644);
    let wrote_big = fd >= 0 && write_all(fd, &src);
    if fd >= 0 {
        sys::close(fd);
    }
    let fd = sys::open(big_path, sys::O_RDONLY, 0);
    let mut back = vec![0u8; BIG];
    let read_big = fd >= 0 && read_all(fd, &mut back);
    if fd >= 0 {
        sys::close(fd);
    }
    let big_ok = wrote_big && read_big && back == src;
    let big_sz = if sys::stat(big_path, &mut st) == 0 { st.size } else { 0 };
    out(format!("  big.bin ({} bytes) write+read: {} (on-disk size={})\n",
        BIG, if big_ok { "OK" } else { "FAIL" }, big_sz).as_bytes());

    // ── crypto canary: distinctive plaintext the host greps the disk for ──────
    let fd = sys::open(b"/fsd/canary.txt\0", sys::O_WRONLY | sys::O_CREAT, 0o644);
    if fd >= 0 {
        write_all(fd, b"ZXCVBNM-FSD-CANARY-QWERTY-0123456789");
        sys::close(fd);
        out(b"  wrote canary.txt (host verifies it is encrypted on disk)\n");
    }

    // ── Data volume: /Library served by fsd (macOS-style mount routing) ───────
    let dnote = b"/Library/note.txt\0";
    let dmsg = b"Data volume (/Library) served by fsd";
    let fd = sys::open(dnote, sys::O_WRONLY | sys::O_CREAT, 0o644);
    let dw = if fd >= 0 { let x = sys::write(fd, dmsg); sys::close(fd); x } else { -1 };
    let fd = sys::open(dnote, sys::O_RDONLY, 0);
    let mut db = [0u8; 64];
    let dn = if fd >= 0 { let x = sys::read(fd, &mut db); sys::close(fd); x } else { -1 };
    let data_ok = dw == dmsg.len() as i64 && dn == dmsg.len() as i64 && &db[..dmsg.len()] == &dmsg[..];
    out(format!("  /Library/note.txt write+read: {} (Data volume off the in-kernel VFS)\n",
        if data_ok { "OK" } else { "FAIL" }).as_bytes());
    out(b"  readdir /Library:");
    let mut di = 0u64;
    let mut ent = sys::DirEntry::zeroed();
    while sys::readdir(b"/Library\0", di, &mut ent) == 1 {
        let nlen = ent.name.iter().position(|&c| c == 0).unwrap_or(ent.name.len());
        out(b" ");
        out(&ent.name[..nlen]);
        di += 1;
        if di > 32 { break; }
    }
    out(b"\n");

    // ── boot-fs pivot: /Volumes was resident, handed off to fsd at fs-ready ───
    // Read the file the kernel seeded into the resident /Volumes and pivoted to fsd.
    let fd = sys::open(b"/Volumes/SEED.txt\0", sys::O_RDONLY, 0);
    let mut vb = [0u8; 64];
    let vn = if fd >= 0 { let x = sys::read(fd, &mut vb); sys::close(fd); x } else { -1 };
    let pivot_ok = vn > 0 && &vb[..vn as usize] == b"seeded from the boot-fs, pivoted to fsd";
    out(b"  /Volumes/SEED.txt (pivoted boot-fs->fsd): ");
    if pivot_ok {
        out(b"\"");
        out(&vb[..vn as usize]);
        out(b"\" OK\n");
    } else {
        out(format!("FAIL (n={})\n", vn).as_bytes());
    }
    // And a fresh write to the pivoted tree (persists on fsd's disk).
    let fd = sys::open(b"/Volumes/pivoted.txt\0", sys::O_WRONLY | sys::O_CREAT, 0o644);
    if fd >= 0 { write_all(fd, b"written after pivot"); sys::close(fd); }

    // ── directories: mkdir + nested file + stat-as-dir + two-level readdir ────
    let _ = sys::mkdir(b"/Library/sub\0", 0o755);
    let mut dst = sys::Stat::zeroed();
    let dir_is_dir = sys::stat(b"/Library/sub\0", &mut dst) == 0 && dst.file_type == 2;
    let fd = sys::open(b"/Library/sub/deep.txt\0", sys::O_WRONLY | sys::O_CREAT, 0o644);
    let nested_ok = fd >= 0 && { let x = write_all(fd, b"nested under a real dir"); sys::close(fd); x };
    // /Library should list "sub"; /Library/sub should list "deep.txt"
    let mut found_sub = false;
    let mut di2 = 0u64;
    let mut e2 = sys::DirEntry::zeroed();
    while sys::readdir(b"/Library\0", di2, &mut e2) == 1 {
        let n = e2.name.iter().position(|&c| c == 0).unwrap_or(e2.name.len());
        if &e2.name[..n] == b"sub" { found_sub = true; }
        di2 += 1; if di2 > 32 { break; }
    }
    let mut found_deep = false;
    di2 = 0;
    while sys::readdir(b"/Library/sub\0", di2, &mut e2) == 1 {
        let n = e2.name.iter().position(|&c| c == 0).unwrap_or(e2.name.len());
        if &e2.name[..n] == b"deep.txt" { found_deep = true; }
        di2 += 1; if di2 > 32 { break; }
    }
    let dirs_ok = dir_is_dir && nested_ok && found_sub && found_deep;
    out(format!("  dirs: mkdir /Library/sub (stat dir={}), /Library has sub={}, sub has deep.txt={} -> {}\n",
        dir_is_dir, found_sub, found_deep, if dirs_ok { "OK" } else { "FAIL" }).as_bytes());

    // ── /Users pivoted onto fsd: home dir seeded, home file persists on fsd ───
    let mut hs = sys::Stat::zeroed();
    let home_is_dir = sys::stat(b"/Users/user\0", &mut hs) == 0 && hs.file_type == 2;
    let fd = sys::open(b"/Users/user/home.txt\0", sys::O_WRONLY | sys::O_CREAT, 0o644);
    let hw = fd >= 0 && { let x = write_all(fd, b"home dir served by fsd"); sys::close(fd); x };
    let fd = sys::open(b"/Users/user/home.txt\0", sys::O_RDONLY, 0);
    let mut hb = [0u8; 32];
    let hn = if fd >= 0 { let x = sys::read(fd, &mut hb); sys::close(fd); x } else { -1 };
    let users_ok = home_is_dir && hw && hn == 22 && &hb[..22] == b"home dir served by fsd";
    out(format!("  /Users pivot: /Users/user is dir={}, home.txt write+read -> {}\n",
        home_is_dir, if users_ok { "OK" } else { "FAIL" }).as_bytes());

    // ── /Applications pivoted onto fsd: app binaries now served from Ring-3 ───
    let mut napps = 0u64;
    let mut ae = sys::DirEntry::zeroed();
    while sys::readdir(b"/Applications\0", napps, &mut ae) == 1 {
        napps += 1;
        if napps > 64 { break; }
    }
    let apps_ok = napps >= 8; // all 8 GUI apps served from fsd
    out(format!("  /Applications on fsd: {} app binaries served from Ring-3 -> {}\n",
        napps, if apps_ok { "OK" } else { "FAIL" }).as_bytes());

    // ── exec-from-fsd: launch a binary that lives only on fsd ─────────────────
    // The kernel seeded /Library/uname into fsd; spawning it forces the loader to
    // read the ELF back out of fsd (chunked) — proving binaries can run off fsd.
    let sp = sys::spawn(b"/Library/uname");
    out(format!("  exec-from-fsd: spawn /Library/uname -> {}\n",
        if sp >= 0 { "launched" } else { "FAIL" }).as_bytes());

    // ── readdir ──────────────────────────────────────────────────────────────
    out(b"  readdir /fsd:");
    let mut idx = 0u64;
    let mut ent = sys::DirEntry::zeroed();
    while sys::readdir(b"/fsd\0", idx, &mut ent) == 1 {
        let nlen = ent.name.iter().position(|&c| c == 0).unwrap_or(ent.name.len());
        out(b" ");
        out(&ent.name[..nlen]);
        idx += 1;
        if idx > 32 {
            break;
        }
    }
    out(b"\n");

    // ── advisory locks ────────────────────────────────────────────────────────
    let lpath = b"/fsd/hello.txt\0";
    let l1 = sys::flock(lpath, 1); // acquire
    let l2 = sys::flock(lpath, 1); // re-acquire should fail (EAGAIN)
    let lu = sys::flock(lpath, 0); // release
    let l3 = sys::flock(lpath, 1); // acquire again OK
    sys::flock(lpath, 0);
    let lock_ok = l1 == 0 && l2 < 0 && lu == 0 && l3 == 0;
    out(format!("  flock hello.txt: acquire={} reacquire={} (expect <0) release={} -> {}\n",
        l1, l2, lu, if lock_ok { "OK" } else { "FAIL" }).as_bytes());

    // ── per-file cap: growing one file past the 256 KiB cap must be rejected ───
    // (loop-written in 512 B units so no >heap buffer is needed).
    let blk = [0u8; 512];
    let fd = sys::open(b"/fsd/huge.bin\0", sys::O_WRONLY | sys::O_CREAT, 0o644);
    let mut quota_enforced = false;
    if fd >= 0 {
        for _ in 0..600 {
            // 600*512 = 300 KiB > 256 KiB cap
            if sys::write(fd, &blk) < 0 {
                quota_enforced = true;
                break;
            }
        }
        sys::close(fd);
    }
    sys::unlink(b"/fsd/huge.bin\0"); // reclaim the partial allocation
    out(format!("  per-file cap (256 KiB): oversized file {}\n",
        if quota_enforced { "rejected (EFBIG) - OK" } else { "NOT rejected - FAIL" }).as_bytes());

    // ── unlink a scratch file, confirm it's gone ─────────────────────────────
    let scratch = b"/fsd/scratch.txt\0";
    let fd2 = sys::open(scratch, sys::O_WRONLY | sys::O_CREAT, 0o644);
    if fd2 >= 0 {
        sys::write(fd2, b"temporary");
        sys::close(fd2);
    }
    sys::unlink(scratch);
    let gone = sys::stat(scratch, &mut st) != 0;
    out(format!("  unlink scratch.txt: {}\n", if gone { "OK (gone)" } else { "STILL PRESENT" }).as_bytes());

    // ── R3-P0: service registry — resolve services by name, not hardcoded pid ────
    // Retry briefly: netd may still be registering "net" when we get here.
    let mut fs_pid = sys::svc_lookup("fs");
    let mut net_pid = sys::svc_lookup("net");
    let mut disp_pid = sys::svc_lookup("display"); // R3-P3: compositor registers "display"
    for _ in 0..50 {
        if fs_pid > 0 && net_pid > 0 && disp_pid > 0 { break; }
        sys::sleep(20);
        if fs_pid <= 0 { fs_pid = sys::svc_lookup("fs"); }
        if net_pid <= 0 { net_pid = sys::svc_lookup("net"); }
        if disp_pid <= 0 { disp_pid = sys::svc_lookup("display"); }
    }
    let missing = sys::svc_lookup("does-not-exist");
    let svc_ok = fs_pid > 0 && net_pid > 0 && disp_pid > 0 && missing < 0;
    out(format!("  R3-P0 registry: \"fs\"->{}, \"net\"->{}, \"display\"->{}, miss->{} -> {}\n",
        fs_pid, net_pid, disp_pid, missing, if svc_ok { "OK" } else { "FAIL" }).as_bytes());

    // ── R3-P1: capability handles — resolve to a handle, send-to-handle, transfer ─
    // Register ourselves, resolve our own name to an unforgeable endpoint handle,
    // send a message to it, and receive it back. Then *transfer* the handle (grant)
    // and use the new handle id — exercising the same kernel path a cross-process
    // transfer takes.
    sys::svc_register("fstest");
    let mut h_ok = false;
    let mut xfer_ok = false;
    let h = sys::svc_lookup_h("fstest");
    if h > 0 {
        let mut mb = [0u8; 32];
        sys::msg_send_h(h, b"ping");
        let mut got = 0i64;
        for _ in 0..20 { got = sys::msgrecv(&mut mb, None); if got > 0 { break; } sys::sleep(5); }
        h_ok = got == 4 && &mb[..4] == b"ping";

        let h2 = sys::handle_grant(h, h); // transfer the endpoint handle (target = self)
        if h2 > 0 {
            sys::msg_send_h(h2, b"xfer");
            let mut got2 = 0i64;
            for _ in 0..20 { got2 = sys::msgrecv(&mut mb, None); if got2 > 0 { break; } sys::sleep(5); }
            xfer_ok = got2 == 4 && &mb[..4] == b"xfer";
        }
    }
    out(format!("  R3-P1 handles: lookup_h={} send-to-handle={} transfer={} -> {}\n",
        h, h_ok, xfer_ok, if h > 0 && h_ok && xfer_ok { "OK" } else { "FAIL" }).as_bytes());
    let r3_ok = svc_ok && h > 0 && h_ok && xfer_ok;

    // ── R8: vDSO fast path — read tick/uptime/clock with no ring transition ──────
    let v_avail = sys::vdso_available();
    let t1 = sys::vdso_tick();
    sys::sleep(40);
    let t2 = sys::vdso_tick();
    let vu = sys::vdso_unix_secs();
    let g = sys::gettime(); // syscall wall-clock (unix secs) to cross-check
    // The vDSO's real value is the no-syscall monotonic read (tick/uptime advancing).
    // unix_secs is PIT-derived and drifts from the RTC under slow TCG emulation, so
    // cross-check it only loosely for sanity (sane epoch + same ballpark as gettime).
    let vu_ms = sys::vdso_uptime_ms();
    let vdso_ok = v_avail && t1 >= 0 && t2 > t1 && vu_ms > 0
        && vu > 1_700_000_000 && g > 0 && (vu - g).abs() <= 60;
    out(format!("  R8 vDSO: avail={} tick {}->{} uptime_ms={} (no-syscall) unix={} (gettime={}) -> {}\n",
        v_avail, t1, t2, vu_ms, vu, g, if vdso_ok { "OK" } else { "FAIL" }).as_bytes());

    // ── R5: fork() — duplicate this process, prove dual return + memory isolation ─
    // marker lives on the stack; read_volatile stops the compiler assuming its value,
    // so the parent's post-fork read genuinely reflects its own (copied) memory.
    let mut marker: u64 = 0x1111;
    let fpid = sys::fork();
    if fpid == 0 {
        // CHILD: we got 0 back. Mutate our PRIVATE copy and exit immediately so we
        // don't re-run the rest of fstest. The parent's `marker` must stay untouched.
        let inherited = unsafe { core::ptr::read_volatile(&marker) };
        marker = 0x2222;
        let after = unsafe { core::ptr::read_volatile(&marker) };
        out(format!(
            "  [child] fork()->0; inherited marker=0x{:x}, set 0x{:x}; child pid={}\n",
            inherited, after, sys::getpid()
        ).as_bytes());
        sys::exit(0);
    }
    sys::sleep(30); // let the child run and exit
    let parent_marker = unsafe { core::ptr::read_volatile(&marker) };
    let fork_ok = fpid > 0 && parent_marker == 0x1111;
    out(format!(
        "  R5 fork: parent got child pid={}, parent marker=0x{:x} (isolated copy) -> {}\n",
        fpid, parent_marker, if fork_ok { "OK" } else { "FAIL" }
    ).as_bytes());

    if small_ok && big_ok && data_ok && pivot_ok && dirs_ok && users_ok && apps_ok && lock_ok && quota_enforced && gone && r3_ok && vdso_ok && fork_ok {
        out(b"\x1b[1;32m[fstest] PASS\x1b[0m - on-disk FS from Ring-3 fsd + R3 registry/handles/display + R8 vDSO + R5 fork\n");
    } else {
        out(b"\x1b[1;31m[fstest] FAIL\x1b[0m\n");
    }
    0
}
