//! Syscall numbers, register-ABI limits, and shared open()/std-fd constants.
//!
//! The MikroOS register ABI: `rax` = syscall number; args in `rdi, rsi, rdx,
//! r10, r8, r9`; the return value (negative = error) comes back in `rax` via
//! `int 0x80`.

// ── Limits ──────────────────────────────────────────────────────────────────

/// Exclusive upper bound of the user address space (user pointers must be below).
pub const USER_TOP: u64 = 0x0000_8000_0000_0000;
pub const MAX_PATH_LEN: usize = 255;
pub const MAX_IO_SIZE: usize = 64 * 1024;
pub const MAX_FDS_PER_PROCESS: usize = 256;

// ── Standard file descriptors ────────────────────────────────────────────────

pub const STDIN: i64 = 0;
pub const STDOUT: i64 = 1;
pub const STDERR: i64 = 2;

// ── open() flags (POSIX-style; passed to the kernel as u64) ──────────────────

pub const O_RDONLY: i32 = 0;
pub const O_WRONLY: i32 = 1;
pub const O_RDWR: i32 = 2;
pub const O_ACCMODE: i32 = 0x3;
pub const O_CREAT: i32 = 0x40;
pub const O_TRUNC: i32 = 0x200;
pub const O_APPEND: i32 = 0x400;

// ── Process / IPC protocol constants ─────────────────────────────────────────

/// `wait(WAIT_ANY)` reaps any child (0 is accepted as a synonym).
pub const WAIT_ANY: u64 = u64::MAX;

/// POSIX signal numbers understood by `kill`. SIGKILL terminates at once;
/// SIGTERM/SIGINT/SIGHUP set a bit in the target's `sig_pending()` mask and
/// escalate to a kill if it isn't read within 5 seconds. Signal 0 only checks.
pub const SIGHUP: i32 = 1;
pub const SIGINT: i32 = 2;
pub const SIGKILL: i32 = 9;
pub const SIGTERM: i32 = 15;

/// `setpriority`/`getpriority` targets.
pub const PRIO_PROCESS: u64 = 0;
pub const PRIO_THREAD: u64 = 1;

/// One CPU's scheduler counters (`sched_stats`). All values since boot.
#[repr(C)]
#[derive(Debug, Clone, Copy, Default)]
pub struct SchedCpuStat {
    pub cpu: u64,
    /// Tasks queued on this CPU's run queue right now.
    pub queued: u64,
    /// Task running on it right now (0 = idle).
    pub running: u64,
    pub dispatches: u64,
    /// Tasks this CPU stole from another CPU's queue while idle.
    pub steals: u64,
    /// Tasks it pulled from a longer queue (load balancing).
    pub balance_pulls: u64,
    /// Dispatches of a task that last ran on another CPU.
    pub migrations: u64,
    /// Low-priority tasks run early by aging (anti-starvation).
    pub aged_picks: u64,
    /// Reschedule IPIs received.
    pub kicks: u64,
    /// Timer interrupts taken (APs: LAPIC; BSP: PIT ticks).
    pub ticks: u64,
}

/// `setpgid(pid, SETPGID_QUERY)` returns pid's process-group id unchanged.
pub const SETPGID_QUERY: u64 = u64::MAX;

/// Upper bound of one process environment block (`env_get`/`env_set`).
pub const ENV_MAX_BYTES: usize = 8192;
/// `svc_notify` kinds.
pub const SVC_NOTIFY_READY: u64 = 0;
pub const SVC_NOTIFY_WATCHDOG: u64 = 1;
pub const SVC_NOTIFY_STOPPING: u64 = 2;

/// `msg_call` dest flag: the low bits are an endpoint handle, not a pid.
pub const MSG_CALL_HANDLE: u64 = 1 << 63;
/// A `msg_call` request is delivered to the callee as an ordinary mailbox message
/// laid out as `[MSG_CALL_MAGIC: u64 LE][call_id: u64 LE][request payload]`; the
/// callee answers with `msg_reply(sender_pid, call_id, ..)`. Call ids are
/// kernel-assigned, unique and never 0. Max payload = 4096 - MSG_CALL_HDR_LEN.
pub const MSG_CALL_MAGIC: u64 = 0x4C4C_4143_4F52_4B4D; // "MKROCALL" (LE bytes)
pub const MSG_CALL_HDR_LEN: usize = 16;

// ── Syscall numbers ───────────────────────────────────────────────────────────
//
// Both the `SYS_*` constants (used by the Ring-3 wrappers) and the `SyscallNumber`
// enum (used by the kernel dispatcher) are generated from this one list, so they
// can never disagree.

/// Define the syscall numbers exactly once, then expand them into both a flat set
/// of `SYS_*` constants and the `SyscallNumber` enum + `from_u64` decoder.
macro_rules! syscall_numbers {
    ($( $(#[$m:meta])* $variant:ident = $num:expr , $cnst:ident );* $(;)?) => {
        $( pub const $cnst: u64 = $num; )*

        /// System call numbers (kernel dispatcher side).
        #[derive(Debug, Clone, Copy, PartialEq, Eq)]
        #[repr(u64)]
        pub enum SyscallNumber {
            $( $(#[$m])* $variant = $num, )*
            /// Invalid / unknown syscall.
            Invalid = 0xFFFF,
        }

        impl SyscallNumber {
            /// Decode a raw `rax` value into a `SyscallNumber` (`Invalid` if unknown).
            pub fn from_u64(n: u64) -> Self {
                match n {
                    $( $num => SyscallNumber::$variant, )*
                    _ => SyscallNumber::Invalid,
                }
            }
        }
    };
}

syscall_numbers! {
    // Process management (0-19)
    Exit = 0, SYS_EXIT;
    Fork = 1, SYS_FORK;
    Exec = 2, SYS_EXEC;
    Wait = 3, SYS_WAIT;
    GetPid = 4, SYS_GETPID;
    GetPPid = 5, SYS_GETPPID;
    Kill = 6, SYS_KILL;
    Yield = 7, SYS_YIELD;
    Sleep = 8, SYS_SLEEP;
    Spawn = 9, SYS_SPAWN;

    // Memory management (20-39)
    Brk = 20, SYS_BRK;
    Mmap = 21, SYS_MMAP;
    Munmap = 22, SYS_MUNMAP;
    Mprotect = 23, SYS_MPROTECT;

    // File operations (40-79)
    Open = 40, SYS_OPEN;
    Close = 41, SYS_CLOSE;
    Read = 42, SYS_READ;
    Write = 43, SYS_WRITE;
    Seek = 44, SYS_SEEK;
    Stat = 45, SYS_STAT;
    Fstat = 46, SYS_FSTAT;
    Mkdir = 47, SYS_MKDIR;
    Rmdir = 48, SYS_RMDIR;
    Unlink = 49, SYS_UNLINK;
    Readdir = 50, SYS_READDIR;
    Chdir = 51, SYS_CHDIR;
    Getcwd = 52, SYS_GETCWD;
    Chmod = 53, SYS_CHMOD;
    Chown = 54, SYS_CHOWN;
    Rename = 55, SYS_RENAME;
    Fsync = 56, SYS_FSYNC;
    Symlink = 57, SYS_SYMLINK;
    Readlink = 58, SYS_READLINK;
    Link = 59, SYS_LINK;

    // IPC (80-99)
    Pipe = 80, SYS_PIPE;
    MsgSend = 81, SYS_MSGSEND;
    MsgRecv = 82, SYS_MSGRECV;
    ShmCreate = 83, SYS_SHMCREATE;
    ShmAttach = 84, SYS_SHMATTACH;
    ShmDetach = 85, SYS_SHMDETACH;

    // Time (100-109)
    GetTime = 100, SYS_GET_TIME;
    SetTime = 101, SYS_SET_TIME;
    NanoSleep = 102, SYS_NANOSLEEP;

    // System info (110-119)
    Uname = 110, SYS_UNAME;
    Sysinfo = 111, SYS_SYSINFO;
    GetUid = 112, SYS_GETUID;
    GetGid = 113, SYS_GETGID;
    SetUid = 114, SYS_SETUID;
    SetGid = 115, SYS_SETGID;
    ProcInfo = 116, SYS_PROCINFO;

    // Network (120-139)
    Socket = 120, SYS_SOCKET;
    Bind = 121, SYS_BIND;
    Listen = 122, SYS_LISTEN;
    Accept = 123, SYS_ACCEPT;
    Connect = 124, SYS_CONNECT;
    Send = 125, SYS_SEND;
    Recv = 126, SYS_RECV;
    NetPing = 127, SYS_NET_PING;
    NetResolve = 128, SYS_NET_RESOLVE;
    NetIfaces = 129, SYS_NET_IFACES;
    NetArp = 130, SYS_NET_ARP;
    NetRoutes = 131, SYS_NET_ROUTES;
    NetIfctl = 132, SYS_NET_IFCTL;

    // Device (140-149)
    Ioctl = 140, SYS_IOCTL;

    // Graphics / framebuffer / terminal (150-167)
    FbInfo = 150, SYS_FB_INFO;
    FbFill = 151, SYS_FB_FILL;
    FbBlit = 152, SYS_FB_BLIT;
    InputPoll = 153, SYS_INPUT_POLL;
    FbPresent = 154, SYS_FB_PRESENT;
    KbdPoll = 155, SYS_KBD_POLL;
    ShellExec = 156, SYS_SHELL_EXEC;
    TermSpawn = 157, SYS_TERM_SPAWN;
    TermPoll = 158, SYS_TERM_POLL;
    FbMap = 159, SYS_FB_MAP;
    TermInput = 160, SYS_TERM_INPUT;
    MemCommit = 161, SYS_MEM_COMMIT;
    ShellInteractive = 162, SYS_SHELL_INTERACTIVE;
    ShellKey = 163, SYS_SHELL_KEY;
    Login = 164, SYS_LOGIN;
    SessionInfo = 165, SYS_SESSION_INFO;
    ListUsers = 166, SYS_LIST_USERS;
    Power = 167, SYS_POWER;
    SvcList = 168, SYS_SVC_LIST;
    SvcCtl = 169, SYS_SVC_CTL;
    /// Blocking receive: like MsgRecv but arg3 = timeout in ticks; parks the
    /// caller (event-driven — woken immediately by a matching MsgSend) until a
    /// message arrives or the timeout elapses. timeout 0 == non-blocking.
    MsgRecvTimeout = 170, SYS_MSGRECV_TIMEOUT;

    /// Tell the display backend that rect (x, y, w, h) just changed. Under
    /// virtio-gpu this issues an explicit host-side flush of just that rect
    /// (see `drivers::virtio_gpu::flush_rect`); a no-op under the BGA backend.
    /// The compositor calls this after every `fb_map`-mapped present.
    FbFlush = 216, SYS_FB_FLUSH;
    /// Battery presence (see `drivers::battery` / `BatteryInfo` for scope).
    BatteryInfo = 217, SYS_BATTERY_INFO;
    /// Decode + play a WAV file's PCM (see `drivers::ac97` for scope — 48 kHz/
    /// 16-bit/stereo only, single-voice, fire-and-forget). arg0/arg1 = the
    /// WAV file's bytes (buf_ptr, len).
    AudioPlay = 218, SYS_AUDIO_PLAY;
    /// Set the system-wide PCM output volume (see `drivers::ac97::set_volume`).
    /// arg0 = percent, 0..100.
    AudioVolume = 219, SYS_AUDIO_VOLUME;
    /// Set the cursor speed multiplier (see `drivers::mouse::set_speed`).
    /// arg0 = percent, 25..400.
    MouseSetSpeed = 220, SYS_MOUSE_SET_SPEED;
    /// Set the keyboard auto-repeat rate/delay (see
    /// `drivers::keyboard::set_typematic`). arg0 = rate (0..31), arg1 = delay
    /// (0..3).
    KbdSetTypematic = 221, SYS_KBD_SET_TYPEMATIC;
    /// Set mouse button behavior (see `drivers::mouse::set_swap_buttons` /
    /// `set_ctrl_click_right`). arg0 = swap_buttons (0/1), arg1 =
    /// ctrl_click_right (0/1).
    MouseSetButtons = 222, SYS_MOUSE_SET_BUTTONS;
    /// Set scroll-wheel speed/direction (see `drivers::mouse::set_scroll_speed`
    /// / `set_scroll_natural`). arg0 = percent (25..400), arg1 = natural (0/1).
    MouseSetScroll = 223, SYS_MOUSE_SET_SCROLL;
    /// First-boot password setup: set the password of an account that has
    /// none yet (user_ptr, user_len, pass_ptr, pass_len). `LOGIN_AGENT`-gated;
    /// refused once the account has a password (use `passwd` then).
    SetInitialPassword = 224, SYS_SET_INITIAL_PASSWORD;
    /// End the authenticated session: terminate the session's apps and return
    /// to the unauthenticated state. `LOGIN_AGENT`- or `DISPLAY_SERVER`-gated.
    Logout = 225, SYS_LOGOUT;
    /// Synchronous IPC call: msg_call(dest, req_buf, req_len, reply_buf,
    /// reply_cap, timeout_ticks). `dest` is a pid, or an endpoint handle with
    /// `MSG_CALL_HANDLE` set. Blocks until the callee's `msg_reply` (returns the
    /// reply's full length; > reply_cap ⇒ truncated), ETIMEDOUT (timeout 0 =
    /// none), or ECONNRESET if the callee dies. The request reaches the callee as
    /// a normal message prefixed by a `MSG_CALL_HDR_LEN` header (see below).
    MsgCall = 226, SYS_MSG_CALL;
    /// msg_reply(caller_pid, call_id, buf, len): answer a `msg_call` this
    /// process received. ENOENT if no such outstanding call is addressed to us.
    MsgReply = 227, SYS_MSG_REPLY;
    /// sig_pending() → pending soft-signal mask (bit n = signal n), cleared by
    /// the read; also cancels the SIGTERM→SIGKILL escalation (5 s grace).
    SigPending = 228, SYS_SIG_PENDING;
    /// setpgid(pid, pgid): pid 0 = self, pgid 0 = pid's own id; pgid
    /// `SETPGID_QUERY` returns pid's current pgid. `kill(-pgid, sig)` signals
    /// the whole group.
    SetPgid = 229, SYS_SETPGID;
    /// Drain keyboard events (`KeyEvent` records: key down/up + modifiers +
    /// the bytes the key produces) into (buf_ptr, max_events). The first call
    /// switches the GUI keyboard path to events: from then on keys go ONLY to
    /// this queue (not the `kbd_poll` byte stream). `INPUT_SERVER`-gated.
    KbdEvents = 244, SYS_KBD_EVENTS;
    /// Select the keyboard layout (arg0 = `KBD_LAYOUT_*`). `INPUT_SERVER`-gated.
    KbdSetLayout = 245, SYS_KBD_SET_LAYOUT;
    /// Return the active keyboard layout id.
    KbdGetLayout = 246, SYS_KBD_GET_LAYOUT;
    /// Create a pipe. arg0 = pointer to `[i32; 2]` receiving `[read_fd, write_fd]`.
    /// Reads block while empty and return 0 once every writer is closed; writes
    /// block while full and fail with EPIPE once every reader is closed.
    /// (The legacy `Pipe = 80` slot was never implemented and stays ENOSYS.)
    PipeNew = 230, SYS_PIPE_NEW;
    /// Duplicate fd arg0 onto fd arg1 (closing what arg1 held); returns arg1.
    /// Redirecting 0/1/2 overrides the console / terminal-capture stdio.
    Dup2 = 231, SYS_DUP2;
    /// Like TermSpawn, with a pre-split argv and caller-chosen stdio. arg0/arg1 =
    /// NUL-separated argv (argv[0] = program), arg2 = pointer to `[i32; 3]`
    /// stdin/stdout/stderr fds from the caller's table (-1 = default capture),
    /// or 0 for all defaults. Returns the child pid.
    TermSpawnEx = 232, SYS_TERM_SPAWN_EX;
    /// statfs(out_ptr): fill a `StatFs` describing the persistent disk
    /// (capacity / used / free / file count). Read-only, ungated.
    StatFs = 248, SYS_STATFS;
    /// getrandom(buf_ptr, len, flags): fill the buffer from the kernel CSPRNG
    /// (ChaCha20 DRBG, reseeded from RDSEED/RDRAND + TSC jitter). `flags` must
    /// be 0; at most 64 KiB per call. Returns the byte count. Ungated.
    GetRandom = 235, SYS_GETRANDOM;
    /// net_fw(op, a, b): inbound packet filter. op 0 = append rule (a = spec,
    /// b = source; see `libmikro::fw_*` for the packing), op 1 = list into
    /// (a = `[u64; 3]` record buffer, b = max records) → count, op 2 = flush,
    /// op 3 = delete rule index a, op 4 = total dropped-packet count. Mutating
    /// ops need NET_ADMIN, list/count NET_DIAG.
    NetFirewall = 236, SYS_NET_FIREWALL;
    /// ntp_sync(server_ptr, flags): SNTP query to the NUL-terminated server
    /// (0 = "pool.ntp.org"). flags bit0 = query only (don't set the clock).
    /// Returns the server's time as Unix seconds. Setting needs SYS_SET_TIME;
    /// query needs NET_CONNECT. Blocking (bounded, ~5 s worst case).
    NtpSync = 237, SYS_NTP_SYNC;
    /// guest_login(): open the temporary guest session (uid `GUEST_UID`, home
    /// `/tmp/guest`, created empty). `LOGIN_AGENT`-gated; no password. While a
    /// guest session is active it resumes it (screen unlock); refused while
    /// another user's session is authenticated.
    GuestLogin = 284, SYS_GUEST_LOGIN;
    /// guest_wipe(): delete the guest's temporary home. `LOGIN_AGENT`- or
    /// `DISPLAY_SERVER`-gated; refused while the guest session is active.
    GuestWipe = 285, SYS_GUEST_WIPE;
    /// boot_info(out_ptr, len): copy up to 16 bytes = four u32 — [flags (bit0
    /// safe mode, bit1 safe mode forced by the failed-boot counter, bit2 smp,
    /// bit3 net, bit4 /etc/boot.conf applied, bit5 desktop milestone reached),
    /// boot attempts without reaching the milestone, failure limit, console
    /// loglevel]. Returns bytes copied. Ungated (read-only).
    BootInfo = 272, SYS_BOOT_INFO;
    /// acpi_info(out_ptr, len): copy up to 32 bytes = eight u32 — [RSDP rev,
    /// flags (bit0 XSDT, bit1 FADT, bit2 \_S5, bit3 HPET, bit4 reset reg),
    /// CPUs, IO-APICs, ISOs, SCI, PM1a_CNT port, table count]. All zero when
    /// ACPI is absent. Returns bytes copied. Ungated (read-only).
    AcpiInfo = 273, SYS_ACPI_INFO;
    /// sock_addr(fd, op, sockaddr_ptr): address-carrying socket ops on a
    /// `SockAddr` (IPv4 or IPv6). op 0 = bind, 1 = connect (TCP: blocking
    /// handshake), 2 = getsockname (out), 3 = getpeername (out).
    SockAddrOp = 278, SYS_SOCK_ADDR;
    /// sock_ctl(fd, op, arg): op 0 = set non-blocking (arg 0/1), 1 = receive
    /// timeout in ms (0 = wait forever; default 5000), 2 = shutdown (arg bit0 =
    /// read side, bit1 = write side → FIN), 3 = poll → `SOCK_POLL_*` bitmask.
    SockCtl = 279, SYS_SOCK_CTL;
    /// resolve_addr(host_ptr, sockaddr_out, family): DNS lookup into a
    /// `SockAddr`. family 0 = any (AAAA first, falls back to A), 2 = A only,
    /// 10 = AAAA only. Returns the family found, or ENOENT.
    NetResolveAddr = 280, SYS_NET_RESOLVE_ADDR;
    /// ping6(addr16_ptr, seq, timeout_ms): one ICMPv6 echo; returns RTT ms.
    NetPing6 = 281, SYS_NET_PING6;
    /// net_sockets(buf, max): fill `NetSockInfo` records (netstat). NET_DIAG.
    NetSockets = 282, SYS_NET_SOCKETS;
    /// net_addrs6(buf, max): fill `NetAddr6` records (IPv6 addresses, the
    /// default router and RA-learned DNS). NET_DIAG.
    NetAddrs6 = 283, SYS_NET_ADDRS6;

    // ── Sockets: datagrams, options, poll, AF_UNIX, statistics (306-311) ────
    /// sendto(fd, buf, len, flags, addr_ptr, addr_len): one datagram to an
    /// explicit destination — a `SockAddr` (UDP, IPv4/IPv6) or a `SockAddrUn`
    /// (AF_UNIX datagram). addr_ptr 0 = the connected peer (like send). Returns
    /// bytes sent. UDP over IPv4 may exceed the MTU (fragmented, max 65507).
    SockSendTo = 306, SYS_SOCK_SENDTO;
    /// recvfrom(fd, buf, len, flags, addr_ptr, addr_len): one datagram (UDP /
    /// AF_UNIX dgram; stream sockets behave like recv). When addr_ptr != 0 the
    /// sender is written there as a `SockAddr` (addr_len >= 24) or `SockAddrUn`
    /// (AF_UNIX, addr_len >= 110). flags `MSG_PEEK` / `MSG_DONTWAIT`.
    SockRecvFrom = 307, SYS_SOCK_RECVFROM;
    /// sockopt(fd, op, level, name, value): op 0 = get (returns the value),
    /// op 1 = set (`value`). Integer options only (`SOL_*` / `SO_*` / `TCP_*` /
    /// `IP_*` in net.rs); time options are milliseconds.
    SockOpt = 308, SYS_SOCK_OPT;
    /// poll(fds_ptr, nfds, timeout_ms): wait until one of `nfds` `PollFd`
    /// entries is ready (sockets, pipe ends; files are always ready).
    /// timeout_ms < 0 (as i64) = forever, 0 = just check. Returns the number of
    /// entries with non-zero `revents` (0 = timed out). Max 64 entries.
    Poll = 309, SYS_POLL;
    /// sock_unix(fd, op, ptr, len): AF_UNIX addressing. op 0 = bind(path),
    /// 1 = connect(path), 2 = getsockname → `SockAddrUn` at ptr, 3 = getpeername,
    /// 4 = socketpair(type = len) → two fds written as [i32; 2] at ptr (fd
    /// ignored). Paths live in a kernel abstract namespace (no VFS node).
    SockUnix = 310, SYS_SOCK_UNIX;
    /// net_stats(kind, buf, max): kind 0 = protocol counters (`NET_STAT_*`
    /// u64 array, returns the count written); kind 1 = per-socket counters
    /// (`NetSockStats` records). NET_DIAG.
    NetStats = 311, SYS_NET_STATS;

    // Block device (180-189) — raw disk sector I/O for the user-space FS server (R2).
    BlkInfo = 180, SYS_BLK_INFO;
    BlkRead = 181, SYS_BLK_READ;
    BlkWrite = 182, SYS_BLK_WRITE;
    // FS server RPC (183-189): the user-space filesystem server (`fsd`) pulls
    // forwarded FS requests and posts replies; kernel FS syscalls for served paths
    // block on these (R2).
    FsNextReq = 183, SYS_FS_NEXT_REQ;
    FsReply = 184, SYS_FS_REPLY;
    // Advisory exclusive lock on a served (fsd) path: arg1 op (1 = lock, 0 = unlock).
    Flock = 185, SYS_FLOCK;
    // fsd → kernel: "mounted and serving"; triggers the boot-fs pivot (R2-P3).
    FsReady = 186, SYS_FS_READY;

    // Raw NIC frame transport for the user-space network daemon (R2 netd, 190-199),
    // gated by HW_NET. The kernel keeps only the thin NIC driver; IP/DHCP/ICMP/TCP
    // move to netd, mirroring the fsd block transport.
    NetDevInfo = 190, SYS_NET_DEV_INFO; // → mac[6] + link-up flag
    NetTx = 191, SYS_NET_TX;            // send one raw ethernet frame
    NetRx = 192, SYS_NET_RX;            // receive one raw frame (non-blocking)

    // User-space driver ABI (R6): direct port I/O, gated by HW_IO_PORT (and scoped
    // to a safe port allowlist). arg0 port, arg1 size (1/2/4), arg2 value (for OUT).
    IoIn = 193, SYS_IO_IN;
    IoOut = 194, SYS_IO_OUT;
    // IRQ→message: a user driver blocks until a device IRQ fires (R6). arg0 irq line.
    IrqSubscribe = 195, SYS_IRQ_SUBSCRIBE;
    IrqWait = 196, SYS_IRQ_WAIT;
    // netd RX ownership (R6-P5): netd becomes the sole NIC RX drainer and feeds the
    // in-kernel stack by injecting the frames it drains.
    NetInject = 197, SYS_NET_INJECT;
    NetOwnRx = 198, SYS_NET_OWN_RX;
    // R6-P7/P8: per-device hardware grants for a user driver — an I/O-port window and
    // an MMIO BAR mapping for a device the caller owns/serves.
    IoGrant = 201, SYS_IO_GRANT;
    MmioMap = 202, SYS_MMIO_MAP;
    // R6-P14: async block I/O submission/completion — submit a read and reap it later,
    // so the caller's CPU is free while the disk works (driven by the ATA completion IRQ).
    BlkSubmit = 203, SYS_BLK_SUBMIT;
    BlkReap = 204, SYS_BLK_REAP;
    // R3-P0: service-name registry — publish/resolve a service by name (discovery layer
    // for the capability-handle model; lets clients find fsd/netd/compositor by name).
    SvcRegister = 205, SYS_SVC_REGISTER;
    SvcLookup = 206, SYS_SVC_LOOKUP;
    // R3-P1: capability-handle object model — unforgeable per-process handles to
    // endpoints/SHM segments, send-to-handle IPC, and handle transfer.
    SvcLookupH = 207, SYS_SVC_LOOKUP_H;
    MsgSendH = 208, SYS_MSG_SEND_H;
    HandleGrant = 209, SYS_HANDLE_GRANT;
    HandleForShm = 210, SYS_HANDLE_FOR_SHM;
    HandleClose = 211, SYS_HANDLE_CLOSE;
    // R8: vDSO fast path — probe the read-only shared time page's user VA (cached by
    // libmikro; reads of tick/uptime/clock then need no ring transition).
    VdsoBase = 212, SYS_VDSO_BASE;
    // Global clipboard: a session-wide copy/paste buffer + a small history ring, so
    // text selected in one app can be pasted in another (and a clipboard manager can
    // list the history). Set replaces the current clip (pushing the old onto history);
    // Get reads the current clip; Hist reads a history entry (or, ptr=0, the count).
    ClipSet = 213, SYS_CLIP_SET;
    ClipGet = 214, SYS_CLIP_GET;
    ClipHist = 215, SYS_CLIP_HIST;

    // Debug (200-209)
    DebugPrint = 200, SYS_DEBUG_PRINT;
    // Structured kernel log ring (dmesg): klog_read(buf, len, since_seq) copies
    // the newest text lines with seq >= since_seq that fit; returns the byte
    // count. Gated by SYS_AUDIT (log lines can contain kernel addresses).
    KlogRead = 240, SYS_KLOG_READ;

    // ── Storage: block devices, volume mount, advisory locks (250-257) ───────
    /// blk_list(buf, max) → number of `BlkDevInfo` records written: every block
    /// device in the kernel registry (disks, then their partitions). Ungated.
    BlkList = 250, SYS_BLK_LIST;
    /// vol_mount(dev_ptr, path_ptr): mount a FAT volume read-only. dev = NUL-
    /// terminated registry name (`sata0p1`) or `/dev/` path; path_ptr 0 =
    /// `/Volumes/<label>`. Returns 0. FS_MOUNT-gated.
    VolMount = 251, SYS_VOL_MOUNT;
    /// vol_umount(path_ptr): unmount a volume mounted by `vol_mount`. FS_MOUNT.
    VolUmount = 252, SYS_VOL_UMOUNT;
    /// flock_fd(fd, op): BSD-flock advisory lock on an open file (per open fd):
    /// op = `LOCK_SH` | `LOCK_EX` | `LOCK_UN`, optionally `| LOCK_NB` (EAGAIN
    /// instead of blocking). Released on unlock, close (lazily) and exit.
    FlockFd = 253, SYS_FLOCK_FD;

    // ── Threads + synchronization (258-265) ──────────────────────────────────
    /// thread_create(entry, stack_top, arg) → tid. Starts a thread of the calling
    /// process at `entry` with `rdi = arg` and `rsp = (stack_top & !15) - 8` (as
    /// if `entry` had just been called). It shares the address space, fds and
    /// credentials; `entry` must never return — end with `thread_exit`.
    ThreadCreate = 258, SYS_THREAD_CREATE;
    /// thread_exit(code): end the calling thread. The last thread to exit ends
    /// the process with `code` (`exit` ends every thread at once).
    ThreadExit = 259, SYS_THREAD_EXIT;
    /// thread_join(tid) → the thread's exit code (as i32 in rax). Blocks until
    /// it exits, then reaps it. EINVAL for self / the main thread; ESRCH if
    /// unknown or already joined.
    ThreadJoin = 260, SYS_THREAD_JOIN;
    /// gettid() → the calling thread's id (the main thread's tid == pid).
    GetTid = 261, SYS_GETTID;
    /// thread_set_fs_base(addr): set the calling thread's FS base (TLS).
    ThreadSetFsBase = 262, SYS_THREAD_SET_FS_BASE;
    /// futex_wait(addr, expected, timeout_ms, pi_owner): if the u32 at `addr`
    /// still equals `expected`, sleep until `futex_wake(addr)` or the timeout
    /// (0 = none) → 0, EAGAIN (value differed), ETIMEDOUT. `pi_owner` (a tid of
    /// this process, 0 = none) is boosted to the caller's priority while it
    /// holds the lock (priority inheritance; dropped at its next futex_wake).
    /// Private futexes: keyed by (address space, VA).
    FutexWait = 263, SYS_FUTEX_WAIT;
    /// futex_wake(addr, n) → number of waiters woken (n = u32::MAX: all).
    FutexWake = 264, SYS_FUTEX_WAKE;
    /// sched_setaffinity(tid, mask): restrict a thread of the calling process
    /// (tid 0 = self) to the CPUs in `mask` (bit n = logical CPU n; 0 = all).
    /// EINVAL if no online CPU is in the mask. mask = u64::MAX queries → returns
    /// the current mask (0 = unrestricted) without changing it.
    SchedSetAffinity = 265, SYS_SCHED_SETAFFINITY;

    // ── Scheduling priorities, clocks, scheduler stats (294-297) ────────────
    /// setpriority(which, who, nice): `which` = `PRIO_PROCESS` (every thread of
    /// process `who`; 0 = the caller's process) or `PRIO_THREAD` (thread `who`
    /// of the caller's process; 0 = the calling thread). nice is clamped to
    /// -20..=19 and maps to a priority level (≤-15 Critical, <0 High, <10
    /// Normal, ≥10 Low). Negative nice (above Normal) needs `PROC_SCHED`;
    /// another user's process needs root. Starvation of low levels is
    /// prevented by aging.
    SetPriority = 294, SYS_SETPRIORITY;
    /// getpriority(which, who) → `20 - nice` (1..=40, never negative, so it
    /// can't be confused with an errno). For `PRIO_PROCESS` the main thread's.
    GetPriority = 295, SYS_GETPRIORITY;
    /// clock_ns() → monotonic nanoseconds since boot (TSC calibrated against
    /// the PIT/HPET; tick resolution before calibration). Ungated.
    ClockNs = 296, SYS_CLOCK_NS;
    /// sched_stats(buf, max) → number of `SchedCpuStat` records written (one
    /// per online CPU). Ungated (counters only).
    SchedStats = 297, SYS_SCHED_STATS;

    // ── Memory management, continued (266-271) ──────────────────────────────
    /// msync(addr, len, flags): write the dirty pages of the MAP_SHARED file
    /// mappings in [addr, addr+len) back to their files (VFS + disk). `flags`:
    /// `MS_SYNC` / `MS_ASYNC` (both synchronous here); `MS_INVALIDATE` ignored.
    Msync = 266, SYS_MSYNC;
    /// setrlimit(resource, value): set the caller's `RLIMIT_RSS` (resident
    /// bytes, enforced at page-fault time — exceeding it kills the process with
    /// ENOMEM) or `RLIMIT_AS` (mapped bytes, enforced by mmap/brk → ENOMEM).
    /// `RLIM_INFINITY` = none. Lowering is always allowed; raising needs root.
    /// Limits are inherited by children.
    SetRlimit = 267, SYS_SETRLIMIT;
    /// getrlimit(resource, out_ptr): store the current limit (u64) at out_ptr.
    GetRlimit = 268, SYS_GETRLIMIT;
    /// meminfo(out_ptr): fill a `MemInfo` (system RAM / free / page cache /
    /// zram / OOM statistics). Ungated.
    MemInfo = 269, SYS_MEMINFO;
    /// proc_meminfo(pid, out_ptr): fill a `ProcMemInfo` for pid (0 = self).
    /// Another user's process needs root.
    ProcMemInfo = 270, SYS_PROC_MEMINFO;
    /// madvise(addr, len, advice): `MADV_DONTNEED` frees the private anonymous
    /// pages of the range (they read back as zero); `MADV_PAGEOUT` asks the
    /// kernel to compress the range's cold pages into zram now; `MADV_NORMAL`
    /// / `MADV_WILLNEED` are accepted no-ops.
    Madvise = 271, SYS_MADVISE;

    // ── Environment, exec, services (300-305) ───────────────────────────────
    /// env_get(buf, len) → size of the caller's environment block: NUL-separated
    /// `KEY=VALUE` entries. Copies min(len, size) bytes; buf 0 = size query.
    EnvGet = 300, SYS_ENV_GET;
    /// env_set(buf, len): replace the caller's environment block (same format,
    /// ≤ `ENV_MAX_BYTES`). Children created by spawn / spawn_ex (env_len 0) /
    /// term_spawn* / fork / exec inherit it.
    EnvSet = 301, SYS_ENV_SET;
    /// execve(argv, argv_len, env, env_len): replace the calling process image
    /// IN PLACE (same pid, credentials, cwd and fds minus close-on-exec ones).
    /// argv = NUL-separated, argv[0] = program path (VFS or fsd-served).
    /// env_len 0 = keep the current environment. Does not return on success.
    /// EBUSY if the process has other live threads.
    Execve = 302, SYS_EXECVE;
    /// spawn_ex(argv, argv_len, env, env_len) → child pid: like `spawn` with an
    /// argv and an explicit environment (env_len 0 = inherit the caller's).
    SpawnEx = 303, SYS_SPAWN_EX;
    /// svc_notify(kind): service-manager notifications from a supervised
    /// service. `SVC_NOTIFY_READY` (readiness: dependants may start),
    /// `SVC_NOTIFY_WATCHDOG` (liveness heartbeat), `SVC_NOTIFY_STOPPING`.
    /// ESRCH if the caller is not a service.
    SvcNotify = 304, SYS_SVC_NOTIFY;
    /// fd_cloexec(fd, op): op 0 = clear close-on-exec, 1 = set, 2 = query
    /// (returns 0/1). Close-on-exec fds are closed by `execve`.
    FdCloexec = 305, SYS_FD_CLOEXEC;

    // ── Display modes (312-313) ──────────────────────────────────────────────
    /// display_modes(buf_ptr, max) → number of `DisplayMode` records written:
    /// the modes the active display backend can set (virtio-gpu: the host's
    /// preferred mode from GET_DISPLAY_INFO plus the standard list; BGA: the
    /// standard list up to the adapter's limits). Exactly one record carries
    /// `DISPLAY_MODE_CURRENT`. Ungated (read-only).
    DisplayModes = 312, SYS_DISPLAY_MODES;
    /// display_set_mode(width, height): switch the scanout to that mode
    /// (virtio-gpu: new 2D resource + SET_SCANOUT; BGA: reprogram XRES/YRES).
    /// The caller's `fb_map` mapping is re-pointed at the new buffer (same user
    /// VA); `fb_info`/`fb_map` report the new geometry. `DISPLAY_SERVER`-gated.
    /// EINVAL for a mode not in the list; ENXIO if no display is active.
    DisplaySetMode = 313, SYS_DISPLAY_SET_MODE;

    // ── USB camera / UVC (330-339) ───────────────────────────────────────────
    // All four are restricted to processes of the logged-in session (uid of
    // the authenticated user); see `kernel::syscall::camera`.
    /// camera_info(out_ptr) → 1 if a UVC camera is attached, else 0; fills a
    /// `CameraInfo`. Also services pending USB root-port hot-plug events.
    CameraInfo = 330, SYS_CAMERA_INFO;
    /// camera_start() → 0: negotiate (probe/commit) and start streaming. One
    /// client at a time (EBUSY); ENXIO if no camera; EIO on device failure.
    /// Streaming stops automatically ~5 s after the client stops fetching
    /// frames (or exits).
    CameraStart = 331, SYS_CAMERA_START;
    /// camera_frame(buf_ptr, buf_len, meta_ptr) → bytes of the newest complete
    /// frame copied (0 = no new frame since the last call); fills a
    /// `CameraFrameMeta`. EMSGSIZE if buf_len is too small (meta.bytes says
    /// how much is needed); ENOTCONN if the caller isn't streaming.
    CameraFrame = 332, SYS_CAMERA_FRAME;
    /// camera_stop() → 0: stop the caller's stream (no-op if not streaming).
    CameraStop = 333, SYS_CAMERA_STOP;

    // ── Disks & volumes (340-349) — Disk Utility; see `kernel::syscall::disks` ─
    /// disk_list(buf, max) → number of `DiskEntry` records written (buf 0 /
    /// max 0: how many exist). Every disk, then its partitions / volumes,
    /// with filesystem, label, mount point and usage where known. Ungated.
    DiskList = 340, SYS_DISK_LIST;
    /// disk_mount(dev_ptr) → 0: mount the FAT volume on device `dev` (NUL-
    /// terminated registry name, e.g. `sata0p1`) read-only at
    /// `/Volumes/<label>`. Any logged-in session user or an admin.
    DiskMount = 341, SYS_DISK_MOUNT;
    /// disk_unmount(dev_ptr) → 0: unmount the volume mounted from `dev`.
    /// Admin-only; EBUSY while a process has a file or its cwd inside it.
    DiskUnmount = 342, SYS_DISK_UNMOUNT;
    /// disk_format(dev_ptr, label_ptr, fs) → 0: start erasing `dev` as a
    /// fresh FAT volume (`fs` = `DISK_FS_FAT16` / `DISK_FS_FAT32`, 0 = by
    /// size). The work is done by `disk_job` steps. Admin-only; refuses the
    /// system disk (EACCES), mounted / busy devices (EBUSY).
    DiskFormat = 343, SYS_DISK_FORMAT;
    /// disk_partition(dev_ptr, count, names_ptr) → 0: write a new GPT on the
    /// whole disk `dev` with `count` (1-4) equal "Basic data" partitions
    /// (names_ptr: NUL-separated partition names, or 0) and re-scan it.
    /// Admin-only; same refusals as `disk_format`.
    DiskPartition = 344, SYS_DISK_PARTITION;
    /// disk_job(out_ptr) → `DISK_JOB_*`: run one bounded step of the caller's
    /// format job and fill a `DiskJobInfo` (progress). DISK_JOB_DONE once.
    DiskJob = 345, SYS_DISK_JOB;
    /// disk_data_usage(out_ptr) → 0: fill a `StatFs` for the Data volume
    /// (the fsd FSD2 store behind /Users, /Applications, ...). Blocks while
    /// fsd answers. ENOSYS if fsd does not support it.
    DiskDataUsage = 346, SYS_DISK_DATA_USAGE;

    // ── User accounts (320-329) ──────────────────────────────────────────────
    /// user_create(name_ptr, name_len, pass_ptr, pass_len, flags): create a
    /// login account. flags bit0 = `USER_CREATE_ADMIN` (Admin role). Admin-only
    /// (root, an Admin-role process, or the compositor while an Admin is
    /// logged in). EINVAL bad name / password, EEXIST taken, EPERM denied.
    UserCreate = 320, SYS_USER_CREATE;
    /// user_delete(name_ptr, name_len): remove an account (and its avatar).
    /// Admin-only; never root, system accounts, or the logged-in user (EBUSY).
    /// The home folder is kept on disk.
    UserDelete = 321, SYS_USER_DELETE;
    /// user_set_avatar(name_ptr, name_len, png_ptr, png_len): set (png_len > 0)
    /// or clear (png_len 0) a user's avatar PNG (≤ `USER_AVATAR_MAX`). The user
    /// themself or an admin. EINVAL if not a sane PNG, E2BIG if too large.
    UserSetAvatar = 322, SYS_USER_SET_AVATAR;
    /// user_get_avatar(name_ptr, name_len, buf_ptr, buf_cap) → the avatar's
    /// byte length (copied only if it fits in buf_cap; buf_cap 0 = size query).
    /// ENOENT if none is set. Ungated: avatars are public (login screen).
    UserGetAvatar = 323, SYS_USER_GET_AVATAR;
    /// user_list(out_ptr, max) → count of `USER_REC_LEN`-byte records (all
    /// accounts, locked included): uid u32 LE, gid u32 LE, role u8 (0 guest,
    /// 1 user, 2 admin, 3 root), flags u8 (`USER_FLAG_*`), 2 pad, name[32]
    /// NUL-padded, 4 reserved. Callers: login agent, display server, or any
    /// process running as a real account. Max 64 records.
    UserList = 324, SYS_USER_LIST;

    // ── Hardware / system information (350-359) ──────────────────────────────
    // Read-only snapshots for the System Information app; see
    // `kernel::syscall::hwinfo`. Ungated: nothing here is secret (no physical
    // addresses, no other users' data). List calls take `(buf_ptr, max)` and
    // return the number of records written; `buf_ptr == 0` or `max == 0`
    // returns the total count instead.
    /// hw_cpu(out_ptr): fill a `HwCpuInfo` (CPUID identity, raw feature
    /// words, caches, TSC frequency, online CPUs).
    HwCpu = 350, SYS_HW_CPU;
    /// hw_pci(buf_ptr, max) → `HwPciDev` records (every PCI function).
    HwPci = 351, SYS_HW_PCI;
    /// hw_usb(buf_ptr, max) → `HwUsbDev` records (devices on the xHCI root ports).
    HwUsb = 352, SYS_HW_USB;
    /// hw_firmware(out_ptr): fill a `HwFirmwareInfo` (ACPI OEM, tables).
    HwFirmware = 353, SYS_HW_FIRMWARE;
    /// hw_kernel(out_ptr): fill a `HwKernelInfo` (version, uptime, the
    /// security features in force as `HW_SEC_*` bits).
    HwKernel = 354, SYS_HW_KERNEL;
    /// hw_devices(out_ptr): fill a `HwDevicesInfo` (display backend, audio,
    /// battery, USB controller).
    HwDevices = 355, SYS_HW_DEVICES;
    /// hw_net(buf_ptr, max) → `HwNetIf` records (name, MAC, IPv4 config, link).
    HwNet = 356, SYS_HW_NET;

    // ── Typed clipboard: image clips (360-369) ───────────────────────────────
    // The global clipboard's current clip is text (ClipSet/ClipGet above,
    // unchanged) OR a PNG image. One current clip: copying text drops the
    // image, copying an image moves the current text to the history (which
    // holds text only). Ungated, like the text clipboard.
    /// clip_set_image(png_ptr, png_len) → png_len: make a PNG the current
    /// clip. EINVAL if it isn't a PNG (signature + IHDR), E2BIG above
    /// `CLIP_IMAGE_MAX`. png_len 0 clears the clipboard.
    ClipSetImage = 360, SYS_CLIP_SET_IMAGE;
    /// clip_get_image(buf_ptr, cap) → the PNG's byte length, copied only if it
    /// fits in `cap` (cap 0 = size probe); 0 when the current clip is not an
    /// image.
    ClipGetImage = 361, SYS_CLIP_GET_IMAGE;
    /// clip_info(out_ptr) → the current clip's format (`CLIP_FMT_*`); with
    /// out_ptr != 0 also fills a `ClipInfo` (size, image dimensions, serial).
    ClipInfo = 362, SYS_CLIP_INFO;
}

/// `clip_info` formats.
pub const CLIP_FMT_NONE: u32 = 0;
pub const CLIP_FMT_TEXT: u32 = 1;
pub const CLIP_FMT_IMAGE: u32 = 2;
/// Largest PNG the clipboard holds (`clip_set_image`).
pub const CLIP_IMAGE_MAX: usize = 16 * 1024 * 1024;

/// `clip_info` result.
#[repr(C)]
#[derive(Debug, Clone, Copy)]
pub struct ClipInfo {
    /// `CLIP_FMT_*`.
    pub format: u32,
    /// Image width / height in pixels (0 for text).
    pub width: u32,
    pub height: u32,
    pub _reserved: u32,
    /// Byte length of the current clip (text bytes or PNG bytes).
    pub bytes: u64,
    /// Bumped on every clipboard change (cache key for viewers).
    pub serial: u64,
}
crate::static_assert_size!(ClipInfo, 32);

impl ClipInfo {
    pub const fn zeroed() -> Self {
        ClipInfo { format: 0, width: 0, height: 0, _reserved: 0, bytes: 0, serial: 0 }
    }
}

/// `user_create` flags.
pub const USER_CREATE_ADMIN: u64 = 1;
/// Largest avatar PNG the kernel stores (`user_set_avatar`).
pub const USER_AVATAR_MAX: usize = 256 * 1024;
/// `user_list` record size and flag bits.
pub const USER_REC_LEN: usize = 48;
pub const USER_FLAG_LOCKED: u8 = 1 << 0;
pub const USER_FLAG_HAS_PASSWORD: u8 = 1 << 1;
pub const USER_FLAG_HAS_AVATAR: u8 = 1 << 2;
/// The account of the current authenticated session.
pub const USER_FLAG_CURRENT: u8 = 1 << 3;
/// A built-in account that cannot be deleted (root).
pub const USER_FLAG_SYSTEM: u8 = 1 << 4;

// ── Memory ABI (SYS_MMAP / SYS_MSYNC / SYS_*RLIMIT / SYS_*MEMINFO) ───────────

/// `mmap` prot bits.
pub const PROT_READ: u64 = 1;
pub const PROT_WRITE: u64 = 2;
pub const PROT_EXEC: u64 = 4;
/// `mmap` flags. A file mapping is `MAP_SHARED` or `MAP_PRIVATE` without
/// `MAP_ANONYMOUS`, with `fd` (arg4) and a page-aligned `offset` (arg5).
pub const MAP_SHARED: u64 = 0x01;
pub const MAP_PRIVATE: u64 = 0x02;
pub const MAP_ANONYMOUS: u64 = 0x20;
/// `msync` flags.
pub const MS_ASYNC: u64 = 1;
pub const MS_INVALIDATE: u64 = 2;
pub const MS_SYNC: u64 = 4;
/// `setrlimit` / `getrlimit` resources (Linux numbering).
pub const RLIMIT_RSS: u64 = 5;
pub const RLIMIT_AS: u64 = 9;
pub const RLIM_INFINITY: u64 = u64::MAX;
/// `madvise` advice values (Linux numbering).
pub const MADV_NORMAL: u64 = 0;
pub const MADV_WILLNEED: u64 = 3;
pub const MADV_DONTNEED: u64 = 4;
pub const MADV_PAGEOUT: u64 = 21;

/// System memory snapshot (`meminfo`). All sizes in bytes.
#[repr(C)]
#[derive(Debug, Clone, Copy)]
pub struct MemInfo {
    /// Installed RAM (every RAM-type memory-map region).
    pub total_ram: u64,
    /// RAM the frame allocator manages.
    pub usable: u64,
    /// Currently free (allocatable) RAM.
    pub free: u64,
    /// Page cache size (memory-mapped file pages).
    pub page_cache: u64,
    pub page_cache_dirty: u64,
    /// Bytes of pages currently held compressed in zram (uncompressed size).
    pub zram_stored: u64,
    /// Compressed size of those pages (the RAM the pool uses).
    pub zram_compressed: u64,
    pub zram_swap_outs: u64,
    pub zram_swap_ins: u64,
    /// Processes killed by the out-of-memory handler since boot.
    pub oom_kills: u64,
    pub kernel_heap_used: u64,
    pub kernel_heap_total: u64,
}
crate::static_assert_size!(MemInfo, 96);

impl MemInfo {
    pub const fn zeroed() -> Self {
        MemInfo {
            total_ram: 0, usable: 0, free: 0, page_cache: 0, page_cache_dirty: 0,
            zram_stored: 0, zram_compressed: 0, zram_swap_outs: 0, zram_swap_ins: 0,
            oom_kills: 0, kernel_heap_used: 0, kernel_heap_total: 0,
        }
    }
}

/// Per-process memory snapshot (`proc_meminfo`). Sizes in bytes.
#[repr(C)]
#[derive(Debug, Clone, Copy)]
pub struct ProcMemInfo {
    pub pid: u64,
    /// Resident private pages (image, heap, stack, mmap, mapped file pages).
    pub rss: u64,
    pub peak_rss: u64,
    /// Mapped virtual size (the RLIMIT_AS quantity).
    pub virt: u64,
    /// Bytes currently compressed in zram.
    pub swapped: u64,
    /// Effective limits (`RLIM_INFINITY` = none; sandbox caps included).
    pub limit_rss: u64,
    pub limit_as: u64,
    /// Page faults serviced.
    pub faults: u64,
}
crate::static_assert_size!(ProcMemInfo, 64);

impl ProcMemInfo {
    pub const fn zeroed() -> Self {
        ProcMemInfo { pid: 0, rss: 0, peak_rss: 0, virt: 0, swapped: 0, limit_rss: 0, limit_as: 0, faults: 0 }
    }
}

// ── Storage ABI (SYS_BLK_LIST / SYS_FLOCK_FD) ────────────────────────────────

/// `flock_fd` operations (BSD values).
pub const LOCK_SH: u64 = 1;
pub const LOCK_EX: u64 = 2;
pub const LOCK_NB: u64 = 4;
pub const LOCK_UN: u64 = 8;

/// `BlkDevInfo::kind`.
pub const BLK_KIND_DISK: u32 = 0;
pub const BLK_KIND_PARTITION: u32 = 1;

/// One record of `blk_list`. Strings are NUL-padded UTF-8.
#[repr(C)]
#[derive(Clone, Copy)]
pub struct BlkDevInfo {
    pub name: [u8; 16],
    pub model: [u8; 48],
    /// Parent disk name (partitions only).
    pub parent: [u8; 16],
    /// Mount point if mounted, else empty.
    pub mounted_on: [u8; 64],
    pub sectors: u64,
    /// First LBA on the parent (partitions only).
    pub start_lba: u64,
    pub sector_size: u32,
    pub kind: u32,
}

impl BlkDevInfo {
    pub const fn zeroed() -> Self {
        BlkDevInfo { name: [0; 16], model: [0; 48], parent: [0; 16], mounted_on: [0; 64], sectors: 0, start_lba: 0, sector_size: 0, kind: 0 }
    }
}

// ── USB camera ABI (SYS_CAMERA_*) ────────────────────────────────────────────

/// `CameraInfo::format` / `CameraFrameMeta::format`.
pub const CAM_FMT_NONE: u32 = 0;
/// Motion-JPEG: every frame is a JPEG (often without DHT — insert the
/// standard tables, see `mikro_uvc::mjpeg`).
pub const CAM_FMT_MJPEG: u32 = 1;
/// Packed 4:2:2, `Y0 U Y1 V`, `width * height * 2` bytes.
pub const CAM_FMT_YUY2: u32 = 2;
/// Planar Y + interleaved UV at half resolution, `width * height * 3 / 2` bytes.
pub const CAM_FMT_NV12: u32 = 3;

/// `CameraInfo::state`.
pub const CAM_STATE_IDLE: u32 = 0;
pub const CAM_STATE_STREAMING: u32 = 1;
/// The last stream failed (device error / unsupported); `camera_start` retries.
pub const CAM_STATE_ERROR: u32 = 2;

/// `camera_info` result. `name` is NUL-padded UTF-8 (the USB product string).
#[repr(C)]
#[derive(Debug, Clone, Copy)]
pub struct CameraInfo {
    pub present: u32,
    pub state: u32,
    /// The format the driver negotiates (or negotiated): `CAM_FMT_*`.
    pub format: u32,
    pub width: u32,
    pub height: u32,
    /// Frame interval in 100 ns units (333333 = 30 fps).
    pub interval: u32,
    /// Buffer size `camera_frame` needs for one frame.
    pub max_frame_bytes: u32,
    pub vendor: u16,
    pub product: u16,
    /// 1 if streaming over bulk, 0 isochronous.
    pub bulk: u32,
    /// Pid streaming right now (0 = none).
    pub owner: u32,
    pub name: [u8; 48],
}
crate::static_assert_size!(CameraInfo, 88);

impl CameraInfo {
    pub const fn zeroed() -> Self {
        CameraInfo {
            present: 0, state: 0, format: 0, width: 0, height: 0, interval: 0, max_frame_bytes: 0,
            vendor: 0, product: 0, bulk: 0, owner: 0, name: [0; 48],
        }
    }
}

/// `camera_frame` metadata.
#[repr(C)]
#[derive(Debug, Clone, Copy)]
pub struct CameraFrameMeta {
    pub format: u32,
    pub width: u32,
    pub height: u32,
    /// Frame size in bytes (also set on EMSGSIZE).
    pub bytes: u32,
    /// Increments per completed frame since streaming started.
    pub sequence: u64,
    /// Kernel uptime (ms) when the frame completed.
    pub timestamp_ms: u64,
    /// Frames dropped by the driver (corrupt / overrun) since start.
    pub dropped: u32,
    pub _reserved: u32,
}
crate::static_assert_size!(CameraFrameMeta, 40);

impl CameraFrameMeta {
    pub const fn zeroed() -> Self {
        CameraFrameMeta { format: 0, width: 0, height: 0, bytes: 0, sequence: 0, timestamp_ms: 0, dropped: 0, _reserved: 0 }
    }
}

// ── Disks & volumes ABI (SYS_DISK_*, 340-349) ────────────────────────────────

/// `DiskEntry::kind`.
pub const DISK_KIND_DISK: u32 = 0;
pub const DISK_KIND_PARTITION: u32 = 1;
/// A filesystem region of a disk that is not a partition-table entry (the
/// system disk's MikroFS root and fsd Data store). `name` is `<disk>:<vol>`.
pub const DISK_KIND_VOLUME: u32 = 2;

/// `DiskEntry::bus`.
pub const DISK_BUS_UNKNOWN: u32 = 0;
pub const DISK_BUS_IDE: u32 = 1;
pub const DISK_BUS_SATA: u32 = 2;
pub const DISK_BUS_NVME: u32 = 3;
pub const DISK_BUS_VIRTIO: u32 = 4;

/// `DiskEntry::fs` (and the `fs` argument of `disk_format`).
pub const DISK_FS_NONE: u32 = 0;
pub const DISK_FS_UNKNOWN: u32 = 1;
pub const DISK_FS_FAT12: u32 = 2;
pub const DISK_FS_FAT16: u32 = 3;
pub const DISK_FS_FAT32: u32 = 4;
pub const DISK_FS_MIKROFS: u32 = 5;
pub const DISK_FS_FSD2: u32 = 6;

/// `DiskEntry::scheme` (disks only).
pub const DISK_SCHEME_NONE: u32 = 0;
pub const DISK_SCHEME_MBR: u32 = 1;
pub const DISK_SCHEME_GPT: u32 = 2;

/// `DiskEntry::flags`.
/// The system (persistence) disk or a region of it: never erasable.
pub const DISK_F_SYSTEM: u32 = 1 << 0;
pub const DISK_F_READ_ONLY: u32 = 1 << 1;
pub const DISK_F_MOUNTED: u32 = 1 << 2;
/// A format / partition job is running on it (or its parent / child).
pub const DISK_F_BUSY: u32 = 1 << 3;
/// `total/used/free_bytes` are valid.
pub const DISK_F_USAGE: u32 = 1 << 4;
/// Disk with registered partitions.
pub const DISK_F_HAS_PARTS: u32 = 1 << 5;
/// The caller passes the kernel's admin check (format/partition/unmount).
pub const DISK_F_CALLER_ADMIN: u32 = 1 << 6;
/// Can be mounted by `disk_mount` (a FAT volume, not mounted).
pub const DISK_F_MOUNTABLE: u32 = 1 << 7;

/// One record of `disk_list`. Strings are NUL-padded UTF-8.
#[repr(C)]
#[derive(Clone, Copy)]
pub struct DiskEntry {
    pub name: [u8; 16],
    /// Parent disk (partitions / volumes).
    pub parent: [u8; 16],
    pub model: [u8; 48],
    /// Volume label (FAT) or GPT partition name.
    pub label: [u8; 48],
    /// Partition type ("Basic data", "FAT32", ...).
    pub type_name: [u8; 32],
    /// Mount point(s) if mounted, else empty.
    pub mounted_on: [u8; 64],
    pub sectors: u64,
    /// First LBA on the parent (partitions / volumes).
    pub start_lba: u64,
    pub total_bytes: u64,
    pub used_bytes: u64,
    pub free_bytes: u64,
    pub sector_size: u32,
    pub kind: u32,
    pub bus: u32,
    pub fs: u32,
    pub scheme: u32,
    pub flags: u32,
}
crate::static_assert_size!(DiskEntry, 288);

impl DiskEntry {
    pub const fn zeroed() -> Self {
        DiskEntry {
            name: [0; 16], parent: [0; 16], model: [0; 48], label: [0; 48], type_name: [0; 32], mounted_on: [0; 64],
            sectors: 0, start_lba: 0, total_bytes: 0, used_bytes: 0, free_bytes: 0,
            sector_size: 0, kind: 0, bus: 0, fs: 0, scheme: 0, flags: 0,
        }
    }
}

/// `disk_job` results.
pub const DISK_JOB_NONE: i64 = 0;
pub const DISK_JOB_RUNNING: i64 = 1;
pub const DISK_JOB_DONE: i64 = 2;

/// `disk_job` progress.
#[repr(C)]
#[derive(Clone, Copy)]
pub struct DiskJobInfo {
    pub done_sectors: u64,
    pub total_sectors: u64,
    /// 0 while running / on success, else the negative errno the job failed with.
    pub error: i64,
    pub device: [u8; 16],
}
crate::static_assert_size!(DiskJobInfo, 40);

impl DiskJobInfo {
    pub const fn zeroed() -> Self {
        DiskJobInfo { done_sectors: 0, total_sectors: 0, error: 0, device: [0; 16] }
    }
}

// ── Hardware / system information ABI (SYS_HW_*, 350-356) ───────────────────
// Strings are NUL-padded ASCII/UTF-8.

/// `hw_cpu` result (160 bytes).
#[repr(C)]
#[derive(Debug, Clone, Copy)]
pub struct HwCpuInfo {
    /// CPUID leaf 0 vendor ("GenuineIntel", "AuthenticAMD", …).
    pub vendor: [u8; 16],
    /// Leaves 0x8000_0002..4 brand string (leading spaces trimmed).
    pub brand: [u8; 48],
    /// Leaf 0x4000_0000 signature when CPUID.1:ECX.31 (hypervisor) is set
    /// ("TCGTCGTCGTCG", "KVMKVMKVM", …), else empty.
    pub hypervisor: [u8; 16],
    /// Display family / model (extended fields folded in) and stepping.
    pub family: u32,
    pub model: u32,
    pub stepping: u32,
    /// CPUs the kernel brought online.
    pub logical_cpus: u32,
    pub max_leaf: u32,
    pub max_ext_leaf: u32,
    /// Raw feature words: CPUID.1 ECX/EDX, CPUID.(7,0) EBX/ECX/EDX,
    /// CPUID.0x8000_0001 ECX/EDX (0 if the leaf is absent).
    pub leaf1_ecx: u32,
    pub leaf1_edx: u32,
    pub leaf7_ebx: u32,
    pub leaf7_ecx: u32,
    pub leaf7_edx: u32,
    pub ext1_ecx: u32,
    pub ext1_edx: u32,
    /// Cache sizes in KiB (0 = not reported).
    pub l1d_kb: u32,
    pub l1i_kb: u32,
    pub l2_kb: u32,
    pub l3_kb: u32,
    /// CPUID.0x8000_0008 address widths (0 = not reported).
    pub phys_bits: u8,
    pub virt_bits: u8,
    pub _pad: [u8; 2],
    /// Calibrated TSC frequency (0 = unknown).
    pub tsc_hz: u64,
}
crate::static_assert_size!(HwCpuInfo, 160);

impl HwCpuInfo {
    pub const fn zeroed() -> Self {
        HwCpuInfo {
            vendor: [0; 16], brand: [0; 48], hypervisor: [0; 16], family: 0, model: 0, stepping: 0,
            logical_cpus: 0, max_leaf: 0, max_ext_leaf: 0, leaf1_ecx: 0, leaf1_edx: 0, leaf7_ebx: 0,
            leaf7_ecx: 0, leaf7_edx: 0, ext1_ecx: 0, ext1_edx: 0, l1d_kb: 0, l1i_kb: 0, l2_kb: 0,
            l3_kb: 0, phys_bits: 0, virt_bits: 0, _pad: [0; 2], tsc_hz: 0,
        }
    }
}

/// One PCI function (`hw_pci`, 32 bytes). No BARs: physical addresses stay
/// in the kernel.
#[repr(C)]
#[derive(Debug, Clone, Copy)]
pub struct HwPciDev {
    pub bus: u8,
    pub dev: u8,
    pub func: u8,
    pub class: u8,
    pub subclass: u8,
    pub prog_if: u8,
    pub revision: u8,
    pub irq_line: u8,
    pub vendor: u16,
    pub device: u16,
    /// Subsystem vendor / device (type-0 headers; 0 otherwise).
    pub sub_vendor: u16,
    pub sub_device: u16,
    /// The kernel driver bound to it ("xhci", "ahci", "ac97", …), "" if none.
    pub driver: [u8; 16],
}
crate::static_assert_size!(HwPciDev, 32);

impl HwPciDev {
    pub const fn zeroed() -> Self {
        HwPciDev {
            bus: 0, dev: 0, func: 0, class: 0, subclass: 0, prog_if: 0, revision: 0, irq_line: 0,
            vendor: 0, device: 0, sub_vendor: 0, sub_device: 0, driver: [0; 16],
        }
    }
}

/// One USB device on an xHCI root port (`hw_usb`, 96 bytes).
#[repr(C)]
#[derive(Debug, Clone, Copy)]
pub struct HwUsbDev {
    /// Root-hub port number (1-based).
    pub port: u8,
    /// xHCI speed: 1 full, 2 low, 3 high, 4 super, 5 super+.
    pub speed: u8,
    /// Device class, or the first interface's class when the device says 0.
    pub class: u8,
    pub subclass: u8,
    pub protocol: u8,
    pub num_interfaces: u8,
    pub _pad: [u8; 2],
    pub vendor: u16,
    pub product: u16,
    /// bcdUSB (0x0200 = USB 2.0).
    pub usb_version: u16,
    pub _rsvd: u16,
    /// Bound class driver ("usbkbd", "usbmouse", "usbtablet", "uvc"), or "".
    pub driver: [u8; 16],
    /// iManufacturer / iProduct strings (printable ASCII), "" if none.
    pub manufacturer: [u8; 32],
    pub product_name: [u8; 32],
}
crate::static_assert_size!(HwUsbDev, 96);

impl HwUsbDev {
    pub const fn zeroed() -> Self {
        HwUsbDev {
            port: 0, speed: 0, class: 0, subclass: 0, protocol: 0, num_interfaces: 0, _pad: [0; 2],
            vendor: 0, product: 0, usb_version: 0, _rsvd: 0, driver: [0; 16], manufacturer: [0; 32],
            product_name: [0; 32],
        }
    }
}

/// One ACPI table in `HwFirmwareInfo` (12 bytes).
#[repr(C)]
#[derive(Debug, Clone, Copy)]
pub struct HwAcpiTable {
    pub signature: [u8; 4],
    pub length: u32,
    pub revision: u8,
    pub checksum_ok: u8,
    pub _pad: [u8; 2],
}
crate::static_assert_size!(HwAcpiTable, 12);

/// Maximum tables listed in `HwFirmwareInfo`.
pub const HW_ACPI_MAX_TABLES: usize = 32;
/// `HwFirmwareInfo::flags`.
pub const HW_ACPI_XSDT: u32 = 1 << 0;
pub const HW_ACPI_FADT: u32 = 1 << 1;
pub const HW_ACPI_S5: u32 = 1 << 2;
pub const HW_ACPI_HPET: u32 = 1 << 3;
pub const HW_ACPI_RESET_REG: u32 = 1 << 4;
pub const HW_ACPI_PCAT_COMPAT: u32 = 1 << 5;

/// `hw_firmware` result (424 bytes). `acpi == 0`: no ACPI found.
#[repr(C)]
#[derive(Debug, Clone, Copy)]
pub struct HwFirmwareInfo {
    pub acpi: u32,
    pub rsdp_revision: u32,
    /// RSDP OEM id (6 chars, NUL-padded).
    pub oem_id: [u8; 8],
    pub flags: u32,
    /// Enabled processors in the MADT.
    pub cpus: u32,
    pub ioapics: u32,
    pub overrides: u32,
    pub sci_irq: u32,
    pub table_count: u32,
    pub tables: [HwAcpiTable; HW_ACPI_MAX_TABLES],
}
crate::static_assert_size!(HwFirmwareInfo, 424);

impl HwFirmwareInfo {
    pub const fn zeroed() -> Self {
        HwFirmwareInfo {
            acpi: 0, rsdp_revision: 0, oem_id: [0; 8], flags: 0, cpus: 0, ioapics: 0, overrides: 0,
            sci_irq: 0, table_count: 0,
            tables: [HwAcpiTable { signature: [0; 4], length: 0, revision: 0, checksum_ok: 0, _pad: [0; 2] }; HW_ACPI_MAX_TABLES],
        }
    }
}

/// `HwKernelInfo::security` bits: protections in force right now.
pub const HW_SEC_NX: u64 = 1 << 0;
pub const HW_SEC_WP: u64 = 1 << 1;
pub const HW_SEC_SMEP: u64 = 1 << 2;
pub const HW_SEC_SMAP: u64 = 1 << 3;
pub const HW_SEC_UMIP: u64 = 1 << 4;
/// Kernel base randomised at boot.
pub const HW_SEC_KASLR: u64 = 1 << 5;
/// User address-space layout randomisation.
pub const HW_SEC_ASLR: u64 = 1 << 6;
pub const HW_SEC_STACK_CANARY: u64 = 1 << 7;
/// Signed-executable policy enforced (else only logged).
pub const HW_SEC_EXEC_SIG: u64 = 1 << 8;
/// Hardware entropy feeding the kernel CSPRNG.
pub const HW_SEC_RDRAND: u64 = 1 << 9;
pub const HW_SEC_RDSEED: u64 = 1 << 10;
/// Per-process syscall filters (seccomp) and sandboxes available.
pub const HW_SEC_SECCOMP: u64 = 1 << 11;

/// `hw_kernel` result (96 bytes).
#[repr(C)]
#[derive(Debug, Clone, Copy)]
pub struct HwKernelInfo {
    /// Kernel version ("0.1.0").
    pub version: [u8; 32],
    /// Build flavour ("release x86_64-mikroos", …).
    pub build: [u8; 32],
    pub uptime_ms: u64,
    pub security: u64,
    /// Scheduler timer frequency.
    pub tick_hz: u32,
    pub cpus_online: u32,
    /// Live processes (zombies excluded).
    pub processes: u32,
    pub _rsvd: u32,
}
crate::static_assert_size!(HwKernelInfo, 96);

impl HwKernelInfo {
    pub const fn zeroed() -> Self {
        HwKernelInfo {
            version: [0; 32], build: [0; 32], uptime_ms: 0, security: 0, tick_hz: 0, cpus_online: 0,
            processes: 0, _rsvd: 0,
        }
    }
}

/// `HwDevicesInfo::display_backend`.
pub const HW_DISPLAY_NONE: u32 = 0;
/// Bochs/QEMU VBE (BGA) linear framebuffer.
pub const HW_DISPLAY_BGA: u32 = 1;
pub const HW_DISPLAY_VIRTIO_GPU: u32 = 2;
/// `HwDevicesInfo::audio`.
pub const HW_AUDIO_NONE: u32 = 0;
pub const HW_AUDIO_AC97: u32 = 1;

/// `hw_devices` result (56 bytes).
#[repr(C)]
#[derive(Debug, Clone, Copy)]
pub struct HwDevicesInfo {
    pub display_backend: u32,
    pub display_width: u32,
    pub display_height: u32,
    pub display_pitch: u32,
    /// Bytes of the current scanout buffer.
    pub display_bytes: u64,
    pub audio: u32,
    pub battery: u32,
    /// xHCI controller running (1/0), its HCIVERSION, root ports and slots.
    pub usb_active: u32,
    pub usb_hci_version: u32,
    pub usb_ports: u32,
    pub usb_slots: u32,
    /// Block devices registered (disks + partitions).
    pub block_devices: u32,
    pub _rsvd: u32,
}
crate::static_assert_size!(HwDevicesInfo, 56);

impl HwDevicesInfo {
    pub const fn zeroed() -> Self {
        HwDevicesInfo {
            display_backend: 0, display_width: 0, display_height: 0, display_pitch: 0, display_bytes: 0,
            audio: 0, battery: 0, usb_active: 0, usb_hci_version: 0, usb_ports: 0, usb_slots: 0,
            block_devices: 0, _rsvd: 0,
        }
    }
}

/// One network interface (`hw_net`, 48 bytes).
#[repr(C)]
#[derive(Debug, Clone, Copy)]
pub struct HwNetIf {
    pub name: [u8; 16],
    pub mac: [u8; 6],
    pub _pad: [u8; 2],
    pub ip: [u8; 4],
    pub netmask: [u8; 4],
    pub gateway: [u8; 4],
    /// 1 = up.
    pub up: u32,
    pub mtu: u32,
    pub _rsvd: u32,
}
crate::static_assert_size!(HwNetIf, 48);

impl HwNetIf {
    pub const fn zeroed() -> Self {
        HwNetIf { name: [0; 16], mac: [0; 6], _pad: [0; 2], ip: [0; 4], netmask: [0; 4], gateway: [0; 4], up: 0, mtu: 0, _rsvd: 0 }
    }
}
