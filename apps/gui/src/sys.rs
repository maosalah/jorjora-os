//! MikroOS GUI syscall surface (Ring-3).
//!
//! The raw `int 0x80` stubs and the file/process/IPC wrappers common with the
//! `userland/` programs live in the shared [`libmikro`] crate (which re-exports
//! [`mikro_abi`]); both are re-exported here so existing `sys::write` /
//! `sys::FbInfo` / `sys::SYS_FB_PRESENT` call sites keep working. Only the
//! GUI-specific wrappers — framebuffer, input, the terminal bridge, SHM, login,
//! and the GUI's own networking/`msgrecv` shapes — live here.

pub use libmikro::*;

/// Read an entire small file into a heap `Vec` (caps at 8 KiB — config files).
/// Returns `None` if the path can't be opened.
pub fn read_file(path: &[u8]) -> Option<alloc::vec::Vec<u8>> {
    let fd = open(path, O_RDONLY, 0);
    if fd < 0 {
        return None;
    }
    let mut out = alloc::vec::Vec::new();
    let mut buf = [0u8; 1024];
    loop {
        let n = read(fd, &mut buf);
        if n <= 0 {
            break;
        }
        out.extend_from_slice(&buf[..n as usize]);
        if out.len() >= 8 * 1024 {
            break;
        }
    }
    close(fd);
    Some(out)
}

/// Read an entire file into a heap `Vec`, with no size cap — for large assets
/// (fonts, wallpaper) loaded from `/etc/system/assets`. Returns `None` if the
/// path can't be opened or is empty.
pub fn read_file_all(path: &[u8]) -> Option<alloc::vec::Vec<u8>> {
    let fd = open(path, O_RDONLY, 0);
    if fd < 0 {
        return None;
    }
    let mut out = alloc::vec::Vec::new();
    // 64 KiB chunks (the kernel's MAX_IO_SIZE) — ~8× fewer syscalls than 8 KiB
    // for a multi-hundred-KiB font or multi-MiB wallpaper.
    let mut buf = alloc::vec![0u8; 64 * 1024];
    loop {
        let n = read(fd, &mut buf);
        if n <= 0 {
            break;
        }
        out.extend_from_slice(&buf[..n as usize]);
    }
    close(fd);
    if out.is_empty() {
        None
    } else {
        Some(out)
    }
}

/// Truncate-create `path` and write `data` in full. Returns true on success.
pub fn write_file(path: &[u8], data: &[u8]) -> bool {
    let fd = open(path, O_WRONLY | O_CREAT | O_TRUNC, 0o644);
    if fd < 0 {
        return false;
    }
    let mut off = 0usize;
    while off < data.len() {
        let n = write(fd, &data[off..]);
        if n <= 0 {
            break;
        }
        off += n as usize;
    }
    close(fd);
    off == data.len()
}

/// Query the active framebuffer geometry. Returns None if not in graphics mode.
pub fn fb_info() -> Option<FbInfo> {
    let mut info = FbInfo::zeroed();
    let r = unsafe { syscall3(SYS_FB_INFO, &mut info as *mut FbInfo as u64, 0, 0) };
    if r < 0 {
        None
    } else {
        Some(info)
    }
}

/// Fill a screen rectangle with an 0xRRGGBB color.
pub fn fb_fill(x: u32, y: u32, w: u32, h: u32, color: u32) {
    unsafe {
        syscall5(SYS_FB_FILL, x as u64, y as u64, w as u64, h as u64, color as u64);
    }
}

/// Blit a tightly-packed `w*h` pixel buffer to (x, y).
pub fn fb_blit(pixels: &[u32], x: u32, y: u32, w: u32, h: u32) {
    unsafe {
        syscall5(SYS_FB_BLIT, pixels.as_ptr() as u64, x as u64, y as u64, w as u64, h as u64);
    }
}

/// Present a full (up to screen-sized) backbuffer to the framebuffer in one copy
/// — the double-buffered compositor's fast path. The first call also makes this
/// process the display owner (the kernel stops drawing its own cursor).
pub fn fb_present(pixels: &[u32], x: u32, y: u32, w: u32, h: u32) {
    unsafe {
        syscall5(SYS_FB_PRESENT, pixels.as_ptr() as u64, x as u64, y as u64, w as u64, h as u64);
    }
}

/// Map the linear framebuffer directly into this process's address space, so the
/// compositor can present by writing/`memcpy`-ing straight into it — no per-frame
/// syscall, no kernel copy. Also makes this process the display owner. Returns
/// None if the kernel couldn't map it (fall back to `fb_present`).
pub fn fb_map() -> Option<FbMap> {
    let mut m = FbMap::zeroed();
    let r = unsafe { syscall3(SYS_FB_MAP, &mut m as *mut FbMap as u64, 0, 0) };
    if r < 0 || m.ptr == 0 {
        None
    } else {
        Some(m)
    }
}

/// Tell the kernel that rect (x, y, w, h) — already written into the `fb_map`
/// buffer by a direct memcpy — just changed. Required after every
/// `fb_map`-mapped present: the kernel can't otherwise observe a raw memcpy
/// into mapped memory, and the virtio-gpu backend needs an explicit flush per
/// changed rect (a no-op, but still safe to call, under the BGA backend).
pub fn fb_flush(x: u32, y: u32, w: u32, h: u32) {
    unsafe {
        syscall5(SYS_FB_FLUSH, x as u64, y as u64, w as u64, h as u64, 0);
    }
}

/// Query battery presence. See `mikro_abi::BatteryInfo` for exactly what this
/// does and doesn't check — it's an ACPI SBST static-table probe, not a live
/// gauge, and correctly reports "no battery" on this kernel's real target
/// (QEMU's default machine types never synthesize one).
pub fn battery_info() -> BatteryInfo {
    let mut info = BatteryInfo::zeroed();
    unsafe { syscall3(SYS_BATTERY_INFO, &mut info as *mut BatteryInfo as u64, 0, 0); }
    info
}

/// Decode + play a WAV file's raw bytes (48 kHz/16-bit/stereo PCM only — see
/// `drivers::ac97`'s scope). Fire-and-forget: a new call preempts whatever is
/// currently playing rather than mixing, and this returns immediately (the
/// kernel kicks off DMA playback and does not block for the clip's
/// duration). Silently does nothing if no audio device was found.
pub fn audio_play(wav_bytes: &[u8]) -> bool {
    unsafe { syscall3(SYS_AUDIO_PLAY, wav_bytes.as_ptr() as u64, wav_bytes.len() as u64, 0) >= 0 }
}

/// Read a sound asset from `/etc/system/assets/sounds/<name>` and play it.
/// Fire-and-forget — see `audio_play`. `name` must NOT include the leading
/// path or a NUL (both are added here).
pub fn play_sound_asset(name: &str) -> bool {
    let mut path = alloc::string::String::from("/etc/system/assets/sounds/");
    path.push_str(name);
    path.push('\0');
    match read_file_all(path.as_bytes()) {
        Some(bytes) => audio_play(&bytes),
        None => false,
    }
}

/// Set the system-wide PCM output volume, 0..100. This is a hardware mixer
/// register (see `drivers::ac97::set_volume`) — it affects every process's
/// audio, not just the caller's, same as a real OS's system volume slider.
pub fn set_volume(percent: u8) {
    unsafe { syscall3(SYS_AUDIO_VOLUME, percent as u64, 0, 0); }
}

/// Poll the current input state (mouse position + buttons).
pub fn input_poll() -> InputState {
    let mut st = InputState::zeroed();
    unsafe { syscall3(SYS_INPUT_POLL, &mut st as *mut InputState as u64, 0, 0); }
    st
}

/// Set the cursor speed multiplier, 25..400 (%). See `drivers::mouse::set_speed`.
pub fn mouse_set_speed(percent: i32) {
    unsafe { syscall3(SYS_MOUSE_SET_SPEED, percent as u64, 0, 0); }
}

/// Set the keyboard auto-repeat rate (0..31, 0=fastest) and delay (0..3,
/// 0=250ms .. 3=1000ms). See `drivers::keyboard::set_typematic`.
pub fn kbd_set_typematic(rate: u8, delay: u8) {
    unsafe { syscall3(SYS_KBD_SET_TYPEMATIC, rate as u64, delay as u64, 0); }
}

/// Left-handed mode (swap primary/secondary buttons) + Ctrl+Click-as-right-click.
/// See `drivers::mouse::set_swap_buttons` / `set_ctrl_click_right`.
pub fn mouse_set_buttons(swap: bool, ctrl_click_right: bool) {
    unsafe { syscall3(SYS_MOUSE_SET_BUTTONS, swap as u64, ctrl_click_right as u64, 0); }
}

/// Scroll-wheel speed (25..400%) and direction (natural = reversed/Mac-style).
/// See `drivers::mouse::set_scroll_speed` / `set_scroll_natural`.
pub fn mouse_set_scroll(percent: i32, natural: bool) {
    unsafe { syscall3(SYS_MOUSE_SET_SCROLL, percent as u64, natural as u64, 0); }
}

/// Drain pending keyboard EVENTS (key down/up + modifiers + the bytes each key
/// types) into `buf` (non-blocking). Returns the count. The first call switches
/// the GUI keyboard path to events: `kbd_poll` sees nothing afterwards. Used by
/// the compositor to intercept global shortcuts (see `wm::keys`).
pub fn kbd_events(buf: &mut [mikro_abi::KeyEvent]) -> usize {
    let n = unsafe { syscall3(SYS_KBD_EVENTS, buf.as_mut_ptr() as u64, buf.len() as u64, 0) };
    if n < 0 {
        0
    } else {
        (n as usize).min(buf.len())
    }
}

/// Select the keyboard layout at runtime — `id` is one of
/// `mikro_abi::KBD_LAYOUT_*` (0 US, 1 UK, 2 French AZERTY, 3 German QWERTZ,
/// 4 Arabic, 5 Dvorak, 6 Colemak; display names in `KBD_LAYOUT_NAMES`).
/// Returns false for an unknown id. Requires INPUT_SERVER (the compositor /
/// in-process Settings). Persist the choice in `DesktopConfig::kbd_layout`;
/// `apply_to_hardware` re-applies it at startup.
pub fn kbd_set_layout(id: u8) -> bool {
    unsafe { syscall3(SYS_KBD_SET_LAYOUT, id as u64, 0, 0) >= 0 }
}

/// The active keyboard layout id (`mikro_abi::KBD_LAYOUT_*`).
pub fn kbd_layout() -> u8 {
    let n = unsafe { syscall3(SYS_KBD_GET_LAYOUT, 0, 0, 0) };
    if n < 0 { 0 } else { n as u8 }
}

/// Drain pending keyboard bytes into `buf` (non-blocking). Returns the count.
pub fn kbd_poll(buf: &mut [u8]) -> usize {
    let n = unsafe { syscall3(SYS_KBD_POLL, buf.as_mut_ptr() as u64, buf.len() as u64, 0) };
    if n < 0 {
        0
    } else {
        n as usize
    }
}

/// Run a real OS shell command line; its console output is written into `out`.
/// Returns the number of bytes produced.
pub fn shell_exec(cmd: &[u8], out: &mut [u8]) -> usize {
    let n = unsafe {
        syscall5(SYS_SHELL_EXEC, cmd.as_ptr() as u64, cmd.len() as u64, out.as_mut_ptr() as u64, out.len() as u64, 0)
    };
    if n < 0 {
        0
    } else {
        n as usize
    }
}

/// Returns true if the global kernel shell is currently awaiting interactive
/// line input (a password sub-flow started by a builtin run via `shell_exec`).
pub fn shell_interactive() -> bool {
    unsafe { syscall3(SYS_SHELL_INTERACTIVE, 0, 0, 0) > 0 }
}

/// Forward one keystroke into the kernel shell's interactive input handler
/// (password prompts). The shell's captured output (masked `*`, erase, result,
/// reprinted prompt) is written into `out`; returns the number of bytes produced.
pub fn shell_key(byte: u8, out: &mut [u8]) -> usize {
    let n = unsafe {
        syscall3(SYS_SHELL_KEY, byte as u64, out.as_mut_ptr() as u64, out.len() as u64)
    };
    if n < 0 { 0 } else { n as usize }
}

/// Spawn a new process from an ELF at `path` (does not replace the caller).
/// Returns the new pid or a negative errno.
pub fn spawn(path: &[u8]) -> i64 {
    unsafe { syscall3(SYS_SPAWN, path.as_ptr() as u64, path.len() as u64, 0) }
}

/// Launch a command line as a real Ring-3 process whose stdout/stderr is
/// captured for this terminal. Returns the child pid on success, or a negative
/// errno (e.g. the command did not resolve to an ELF program — run it as a
/// builtin via `shell_exec` instead).
pub fn term_spawn(cmd: &[u8]) -> i64 {
    unsafe { syscall3(SYS_TERM_SPAWN, cmd.as_ptr() as u64, cmd.len() as u64, 0) }
}

/// Drain a captured child's pending console output into `out` and read its run
/// state into `status`. Returns the number of output bytes copied.
pub fn term_poll(child: u64, out: &mut [u8], status: &mut TermStatus) -> usize {
    let n = unsafe {
        syscall5(
            SYS_TERM_POLL,
            child,
            out.as_mut_ptr() as u64,
            out.len() as u64,
            status as *mut TermStatus as u64,
            0,
        )
    };
    if n < 0 {
        0
    } else {
        n as usize
    }
}

/// Send SIGKILL to a process. Returns 0 on success or a negative errno.
pub fn kill(pid: u64) -> i64 {
    unsafe { syscall3(SYS_KILL, pid, 9, 0) }
}

/// Forward keyboard input into a captured child's stdin (it arrives on the
/// child's `read(fd 0)`). Used by the terminal to drive interactive programs.
pub fn term_input(child: u64, data: &[u8]) -> i64 {
    unsafe { syscall3(SYS_TERM_INPUT, child, data.as_ptr() as u64, data.len() as u64) }
}

/// Cooperative DNS resolve. `host` must be NUL-terminated. Blocks (from the
/// caller's view) without freezing the system; returns the packed IPv4
/// (a.b.c.d → 0xAABBCCDD, ≥0) or a negative errno.
pub fn net_resolve(host: &[u8]) -> i64 {
    unsafe { syscall3(SYS_NET_RESOLVE, host.as_ptr() as u64, 0, 0) }
}

/// Cooperative ICMP echo to `ip_be` (packed IPv4, a.b.c.d → 0xAABBCCDD) seq `seq`.
/// Blocks (from the caller's view) until the reply arrives or times out, but the
/// kernel keeps the rest of the system running meanwhile. Returns RTT ms (≥0) on
/// reply, or a negative errno (no reply / error).
pub fn net_ping(ip_be: u32, seq: u32) -> i64 {
    // arg2 = per-probe timeout in milliseconds.
    unsafe { syscall3(SYS_NET_PING, ip_be as u64, seq as u64, 500) }
}

/// Administer the network link (requires NET_ADMIN). `op`: 0 = eth0 down,
/// 1 = eth0 up, 2 = DHCP renew. Returns 1 on success, 0 if no-op, else negative.
pub fn net_ifctl(op: u64) -> i64 {
    unsafe { syscall3(SYS_NET_IFCTL, op, 0, 0) }
}

/// eth0's IPv4 configuration (net_ifctl op 3; NET_ADMIN).
pub fn net_config() -> Option<mikro_abi::NetConfig> {
    let mut c = mikro_abi::NetConfig::default();
    let r = unsafe { syscall3(SYS_NET_IFCTL, 3, &mut c as *mut mikro_abi::NetConfig as u64, 0) };
    if r > 0 { Some(c) } else { None }
}

/// Configure eth0 statically (net_ifctl op 4). False if the kernel rejected it
/// (invalid address/mask/gateway) or the caller lacks NET_ADMIN.
pub fn net_set_static(cfg: &mikro_abi::NetConfig) -> bool {
    unsafe { syscall3(SYS_NET_IFCTL, 4, cfg as *const mikro_abi::NetConfig as u64, 0) > 0 }
}

/// Read interface records into `out` (requires NET_DIAG). Returns the count
/// written, or a negative errno. Used to read eth0's link state + IP for the
/// tray Wi-Fi indicator and the Network settings panel.
pub fn net_ifaces(out: &mut [NetIface]) -> i64 {
    unsafe { syscall3(SYS_NET_IFACES, out.as_mut_ptr() as u64, out.len() as u64, 0) }
}

/// Send `buf` to process `dest`'s mailbox.
pub fn msgsend(dest: u64, buf: &[u8]) -> i64 {
    unsafe { syscall3(SYS_MSGSEND, dest, buf.as_ptr() as u64, buf.len() as u64) }
}

/// R3: resolve the display server ("display") to an unforgeable **endpoint handle**,
/// retrying until the compositor has registered itself. Returns the handle (>0) or 0.
/// Holding the handle authorizes IPC to the compositor (capability model) without
/// relying on the kernel's hardcoded display-server role ACL.
pub fn connect_display() -> i64 {
    for _ in 0..3000 {
        let h = svc_lookup_h("display");
        if h > 0 {
            return h;
        }
        sleep(1);
    }
    0
}

/// Send a wsproto message to the display server. `handle` (from
/// `connect_display`) seeds the process-wide cached endpoint; the send itself
/// goes through `display_send_to`, so it gets the same reconnect handling.
pub fn display_send(handle: i64, fallback_pid: u64, msg: &[u8]) -> i64 {
    use core::sync::atomic::Ordering;
    if handle > 0 && DISPLAY_H.load(Ordering::Relaxed) <= 0 {
        DISPLAY_H.store(handle, Ordering::Relaxed);
    }
    display_send_to(fallback_pid, msg)
}

/// Process-cached display-server endpoint handle (R3): 0 = not yet resolved.
static DISPLAY_H: core::sync::atomic::AtomicI64 = core::sync::atomic::AtomicI64::new(0);
/// Process-cached pid of the display server (see `display_server_pid`).
static DISPLAY_PID: core::sync::atomic::AtomicU64 = core::sync::atomic::AtomicU64::new(0);

/// Forget the cached display server (handle + pid) so the next use re-resolves
/// the `"display"` service — called when a send fails (the compositor died)
/// or a restarted compositor shows up under a new pid.
pub fn invalidate_display() {
    use core::sync::atomic::Ordering;
    let h = DISPLAY_H.swap(0, Ordering::Relaxed);
    if h > 0 {
        let _ = handle_close(h);
    }
    DISPLAY_PID.store(0, Ordering::Relaxed);
}

fn display_handle() -> i64 {
    use core::sync::atomic::Ordering;
    let mut h = DISPLAY_H.load(Ordering::Relaxed);
    if h <= 0 {
        h = svc_lookup_h("display");
        if h > 0 {
            DISPLAY_H.store(h, Ordering::Relaxed);
        }
    }
    h
}

fn raw_display_send(fallback_pid: u64, msg: &[u8]) -> i64 {
    let h = display_handle();
    if h > 0 {
        msg_send_h(h, msg)
    } else {
        let pid = display_server_pid();
        msgsend(if pid != 0 { pid } else { fallback_pid }, msg)
    }
}

/// Send a wsproto message to the display server, resolving (and caching) the
/// `"display"` endpoint handle on first use — so call sites need only the legacy
/// compositor pid as a fallback. The drop-in replacement for `msgsend(server, …)`
/// that routes GUI clients over the R3 capability-handle path (with a safe fallback
/// to the legacy display-server ACL until `"display"` is registered).
///
/// Compositor restarts are transparent (B-4): every REGISTER sent through here
/// is remembered (see `client_reg`), window ids are translated if the new
/// compositor had to re-number a window, and a send that fails because the
/// old compositor is gone re-resolves the service, re-registers every window
/// with the new compositor, and retries once.
pub fn display_send_to(fallback_pid: u64, msg: &[u8]) -> i64 {
    let tag = crate::wsproto::tag(msg);
    let mut out = [0u8; 256];
    let n = msg.len().min(out.len());
    out[..n].copy_from_slice(&msg[..n]);
    let out = &mut out[..n];
    client_reg::on_send(tag, out);
    let r = raw_display_send(fallback_pid, out);
    if r >= 0 {
        return r;
    }
    // The server endpoint is gone (compositor crashed / restarting). Re-resolve;
    // if a (new) server is up, re-adopt our windows there and retry once.
    let old = DISPLAY_PID.load(core::sync::atomic::Ordering::Relaxed);
    invalidate_display();
    let now = display_server_pid();
    if now == 0 {
        return r;
    }
    if now != old && tag != crate::wsproto::REGISTER {
        client_reg::reconnect_all();
    }
    client_reg::translate_out(out);
    raw_display_send(fallback_pid, out)
}

/// Receive a message into `buf` (non-blocking). Returns bytes or negative.
pub fn msgrecv(buf: &mut [u8]) -> i64 {
    unsafe { syscall3(SYS_MSGRECV, buf.as_mut_ptr() as u64, buf.len() as u64, 0) }
}

/// Receive a message and the sender's PID (non-blocking). Returns `(bytes,
/// sender_pid)`; `bytes` is 0 when the mailbox is empty.
pub fn msgrecv_from(buf: &mut [u8]) -> (usize, u64) {
    let mut from: u64 = 0;
    let n = unsafe {
        syscall3(SYS_MSGRECV, buf.as_mut_ptr() as u64, buf.len() as u64, &mut from as *mut u64 as u64)
    };
    if n <= 0 {
        (0, 0)
    } else {
        // Never report more bytes than the buffer can hold: the caller slices
        // `&buf[..bytes]`, so a too-large count would panic. The kernel already
        // clamps to `buf.len()`, but this guards against any spurious return value
        // (defence in depth) so a malformed reply can't take down the client.
        ((n as usize).min(buf.len()), from)
    }
}

/// Blocking receive with a timeout in TICKS (100 Hz, so `ticks` × 10 ms). Parks
/// the caller until a message arrives (woken immediately by a sender — no polling
/// latency) or the timeout elapses. Returns `(bytes, sender_pid)`; `bytes` is 0
/// on timeout. A `timeout` of 0 is non-blocking (identical to `msgrecv_from`).
pub fn msgrecv_from_timeout(buf: &mut [u8], timeout_ticks: u64) -> (usize, u64) {
    let mut from: u64 = 0;
    let n = unsafe {
        syscall5(
            SYS_MSGRECV_TIMEOUT,
            buf.as_mut_ptr() as u64,
            buf.len() as u64,
            &mut from as *mut u64 as u64,
            timeout_ticks,
            0,
        )
    };
    if n <= 0 {
        (0, 0)
    } else {
        ((n as usize).min(buf.len()), from)
    }
}

/// Pid of the real display server: the owner of the kernel-registered
/// "display" service, a name only a `DISPLAY_SERVER` holder may register.
/// Unlike `find_pid_by_name(b"compositor")` (a substring match any process can
/// satisfy by naming itself so) this cannot be spoofed. Cached once found
/// (re-resolved after `invalidate_display`, i.e. after a compositor restart);
/// 0 if no compositor has registered yet.
pub fn display_server_pid() -> u64 {
    use core::sync::atomic::Ordering;
    let mut pid = DISPLAY_PID.load(Ordering::Relaxed);
    if pid == 0 {
        let r = svc_lookup("display");
        if r > 0 {
            pid = r as u64;
            DISPLAY_PID.store(pid, Ordering::Relaxed);
        }
    }
    pid
}

/// Message from `from` that isn't the cached display server: accept it iff a
/// restarted compositor now owns the "display" service under that pid (then
/// switch to it and re-register every window there). One lookup per such
/// message; a same-uid spammer can't forge the service owner.
fn adopt_new_server(from: u64) -> bool {
    use core::sync::atomic::Ordering;
    if from == 0 {
        return false;
    }
    let r = svc_lookup("display");
    if r <= 0 || r as u64 != from {
        return false;
    }
    let old = DISPLAY_PID.load(Ordering::Relaxed);
    invalidate_display();
    DISPLAY_PID.store(from, Ordering::Relaxed);
    if old != from {
        debug(alloc::format!("[client] display server changed (pid {} -> {}); re-registering windows", old, from).as_bytes());
        client_reg::reconnect_all();
    }
    true
}

/// Periodic liveness probe (≈ once a second, from the receive path): a client
/// that is idle (sends nothing) still notices a compositor restart even if the
/// RECONNECT broadcast was missed.
fn probe_server() {
    use core::sync::atomic::{AtomicI64, Ordering};
    static LAST: AtomicI64 = AtomicI64::new(0);
    static CALLS: AtomicI64 = AtomicI64::new(0);
    // vDSO clock (no syscall); without it, every 64th receive.
    let ms = vdso_uptime_ms();
    let now = if ms >= 0 { ms / 1000 } else { CALLS.fetch_add(1, Ordering::Relaxed) / 64 };
    if LAST.load(Ordering::Relaxed) == now {
        return;
    }
    LAST.store(now, Ordering::Relaxed);
    if !client_reg::has_windows() {
        return;
    }
    let r = svc_lookup("display");
    let cur = DISPLAY_PID.load(Ordering::Relaxed);
    if r > 0 && cur != 0 && r as u64 != cur {
        let _ = adopt_new_server(r as u64);
    }
}

/// Post-process one message from the display server: swallow the internal
/// RECONNECT / re-registration replies, translate window ids. Returns false
/// if the message must not reach the app.
fn server_msg(buf: &mut [u8]) -> bool {
    match crate::wsproto::tag(buf) {
        crate::wsproto::RECONNECT => {
            client_reg::reconnect_all();
            false
        }
        crate::wsproto::REGISTERED => client_reg::on_registered(buf),
        _ => {
            client_reg::translate_in(buf);
            true
        }
    }
}

/// `msgrecv_from`, keeping only messages sent by the display server. Clients
/// act on server→client opcodes (KEY, MOUSE, CLOSEREQ, …) as genuine user input,
/// so a message from any other process — e.g. a same-uid app injecting
/// `rm -rf ~\n` as KEY bytes into the terminal — is silently dropped. A message
/// from a *restarted* compositor (the new owner of the "display" service) is
/// accepted and triggers re-registration (see `display_send_to`).
pub fn msgrecv_from_server(buf: &mut [u8]) -> (usize, u64) {
    probe_server();
    loop {
        let (n, from) = msgrecv_from(buf);
        if n == 0 {
            return (0, 0);
        }
        if from == display_server_pid() || adopt_new_server(from) {
            if server_msg(&mut buf[..n]) {
                return (n, from);
            }
        }
    }
}

/// `msgrecv_from_timeout` with the same sender filter as `msgrecv_from_server`.
/// After a dropped message the remaining drain is non-blocking, so a spammer
/// can't keep extending the caller's wait.
pub fn msgrecv_from_server_timeout(buf: &mut [u8], timeout_ticks: u64) -> (usize, u64) {
    probe_server();
    let (n, from) = msgrecv_from_timeout(buf, timeout_ticks);
    if n == 0 {
        return (0, 0);
    }
    if from == display_server_pid() || adopt_new_server(from) {
        if server_msg(&mut buf[..n]) {
            return (n, from);
        }
    }
    msgrecv_from_server(buf)
}

/// Client-side window registry: what each window was REGISTERed with, so the
/// library can re-register it with a restarted compositor (B-4) without the
/// app's involvement. `wid` is the id the app knows; `srv` the id the current
/// compositor uses (equal unless the new compositor had to re-number it).
/// GUI processes are single-threaded, so a plain cell is enough.
mod client_reg {
    use crate::wsproto;

    const MAX: usize = 16;

    #[derive(Clone, Copy)]
    struct Entry {
        used: bool,
        reg: [u8; 80], // the REGISTER message (tail included)
        reg_len: usize,
        wid: u32,
        srv: u32,
        awaiting: bool, // a REGISTERED reply is still due for this entry
        tabs: [u8; 256], // the last TABS message (republished after a restart)
        tabs_len: usize,
        cursor: u8,
    }
    const EMPTY: Entry = Entry { used: false, reg: [0; 80], reg_len: 0, wid: 0, srv: 0, awaiting: false, tabs: [0; 256], tabs_len: 0, cursor: 0 };

    struct Table(core::cell::UnsafeCell<[Entry; MAX]>);
    unsafe impl Sync for Table {}
    static TABLE: Table = Table(core::cell::UnsafeCell::new([EMPTY; MAX]));

    fn table() -> &'static mut [Entry; MAX] {
        unsafe { &mut *TABLE.0.get() }
    }

    fn rd32(b: &[u8], o: usize) -> u32 {
        wsproto::rd_u32(b, o)
    }
    fn wr32(b: &mut [u8], o: usize, v: u32) {
        if o + 4 <= b.len() {
            b[o..o + 4].copy_from_slice(&v.to_le_bytes());
        }
    }

    pub(super) fn has_windows() -> bool {
        table().iter().any(|e| e.used && e.wid != 0)
    }

    /// Translate an outgoing message's window id (app id → server id).
    pub(super) fn translate_out(msg: &mut [u8]) {
        let Some(o) = wsproto::window_id_offset(wsproto::tag(msg)) else { return };
        let w = rd32(msg, o);
        if let Some(e) = table().iter().find(|e| e.used && e.wid == w && e.wid != 0) {
            wr32(msg, o, e.srv);
        }
    }

    /// Translate an incoming message's window id (server id → app id).
    pub(super) fn translate_in(msg: &mut [u8]) {
        let Some(o) = wsproto::window_id_offset(wsproto::tag(msg)) else { return };
        let w = rd32(msg, o);
        if let Some(e) = table().iter().find(|e| e.used && e.srv == w && e.wid != 0) {
            wr32(msg, o, e.wid);
        }
    }

    /// Bookkeeping for a message about to be sent (before translation).
    pub(super) fn on_send(tag: u8, msg: &mut [u8]) {
        let t = table();
        match tag {
            wsproto::REGISTER => {
                // A transient-for parent id in the tail is an app id too.
                if msg.len() >= 73 {
                    let p = rd32(msg, 69);
                    if let Some(e) = t.iter().find(|e| e.used && e.wid == p && p != 0) {
                        wr32(msg, 69, e.srv);
                    }
                }
                if let Some(e) = t.iter_mut().find(|e| !e.used) {
                    *e = EMPTY;
                    e.used = true;
                    let n = msg.len().min(e.reg.len());
                    e.reg[..n].copy_from_slice(&msg[..n]);
                    e.reg_len = n;
                    e.awaiting = true;
                }
                return;
            }
            wsproto::CLOSE => {
                let w = rd32(msg, 1);
                translate_out(msg);
                if let Some(e) = t.iter_mut().find(|e| e.used && e.wid == w) {
                    *e = EMPTY;
                }
                return;
            }
            wsproto::TABS => {
                let w = rd32(msg, 1);
                if let Some(e) = t.iter_mut().find(|e| e.used && e.wid == w) {
                    let n = msg.len().min(e.tabs.len());
                    e.tabs[..n].copy_from_slice(&msg[..n]);
                    e.tabs_len = n;
                }
            }
            wsproto::CURSOR => {
                let (w, shape) = wsproto::parse_cursor(msg);
                if let Some(e) = t.iter_mut().find(|e| e.used && e.wid == w) {
                    e.cursor = shape;
                }
            }
            _ => {}
        }
        translate_out(msg);
    }

    /// A REGISTERED reply: pair it with the oldest registration awaiting one.
    /// The first reply for a window goes to the app; a re-registration's reply
    /// only updates the server id (the app keeps using its original id).
    pub(super) fn on_registered(msg: &mut [u8]) -> bool {
        let id = rd32(msg, 1);
        let Some(e) = table().iter_mut().find(|e| e.used && e.awaiting) else { return true };
        e.awaiting = false;
        if e.wid == 0 {
            e.wid = id;
            e.srv = id;
            return true;
        }
        e.srv = id;
        let (wid, tabs_len, cursor) = (e.wid, e.tabs_len, e.cursor);
        let tabs = e.tabs;
        // Republish per-window state the new compositor doesn't have.
        if tabs_len > 0 {
            let mut m = tabs;
            wr32(&mut m, 1, id);
            let _ = super::raw_display_send(0, &m[..tabs_len]);
        }
        if cursor != 0 {
            let _ = super::raw_display_send(0, wsproto::cursor(id, cursor).as_slice());
        }
        // The surface already holds the last frame; ask for a full repaint of it.
        let _ = super::raw_display_send(0, wsproto::commit(id, 0, 0, 0, 0).as_slice());
        super::debug(alloc::format!("[client] window {} re-adopted by the display server as {}", wid, id).as_bytes());
        false
    }

    /// Re-REGISTER every known window with the (new) display server.
    pub(super) fn reconnect_all() {
        let t = table();
        // Snapshot first: sending may re-enter nothing, but keep it simple.
        for i in 0..MAX {
            if !t[i].used {
                continue;
            }
            let mut m = [0u8; 80];
            let n = t[i].reg_len;
            m[..n].copy_from_slice(&t[i].reg[..n]);
            let n = n.max(73);
            let flags = wsproto::rd_u16(&m, 63) | wsproto::REG_RECONNECT;
            m[63..65].copy_from_slice(&flags.to_le_bytes());
            wr32(&mut m, 65, t[i].srv);
            // Parent (app id in the stored copy? no: stored after parent
            // translation, i.e. the OLD server id) → the parent's app id is
            // what the new server will know it by after its own re-adoption.
            let p = rd32(&m, 69);
            if let Some(pe) = t.iter().find(|e| e.used && e.srv == p && p != 0) {
                wr32(&mut m, 69, pe.srv);
            }
            t[i].awaiting = true;
            let _ = super::raw_display_send(0, &m[..n]);
        }
    }
}

/// Create a shared-memory segment of `size` bytes. Returns its id (≥ 1) or a
/// negative errno.
pub fn shm_create(size: usize) -> i64 {
    unsafe { syscall3(SYS_SHMCREATE, size as u64, 0, 0) }
}

/// Map shared-memory segment `id` into this process. Returns the `ShmMap` (with
/// the user VA) on success.
pub fn shm_attach(id: u64) -> Option<ShmMap> {
    let mut m = ShmMap::zeroed();
    let r = unsafe { syscall3(SYS_SHMATTACH, id, &mut m as *mut ShmMap as u64, 0) };
    if r < 0 || m.ptr == 0 {
        None
    } else {
        Some(m)
    }
}

/// Display-server variant of `shm_attach`: map client `owner`'s segment `id`
/// only if the kernel confirms `owner` actually created it (so a client can't
/// name another client's surface in a REGISTER and have us map it).
pub fn shm_attach_for(id: u64, owner: u64) -> Option<ShmMap> {
    if owner == 0 {
        return None;
    }
    let mut m = ShmMap::zeroed();
    let r = unsafe { syscall3(SYS_SHMATTACH, id, &mut m as *mut ShmMap as u64, owner) };
    if r < 0 || m.ptr == 0 {
        None
    } else {
        Some(m)
    }
}

/// Unmap shared-memory segment `id` from this process.
pub fn shm_detach(id: u64) -> i64 {
    unsafe { syscall3(SYS_SHMDETACH, id, 0, 0) }
}

/// Authenticate a user. Returns the uid (>= 0) on success, negative on failure.
/// Requires `LOGIN_AGENT` (granted to `/system/greeter`).
pub fn login(username: &[u8], password: &[u8]) -> i64 {
    unsafe {
        syscall5(
            SYS_LOGIN,
            username.as_ptr() as u64, username.len() as u64,
            password.as_ptr() as u64, password.len() as u64,
            0,
        )
    }
}

/// First-boot: set the initial password of an account that has none (login
/// returned -EAGAIN). 0 on success; -EINVAL if too short, -EPERM otherwise.
pub fn set_initial_password(username: &[u8], password: &[u8]) -> i64 {
    unsafe {
        syscall5(
            SYS_SET_INITIAL_PASSWORD,
            username.as_ptr() as u64, username.len() as u64,
            password.as_ptr() as u64, password.len() as u64,
            0,
        )
    }
}

/// Open the temporary guest session (no password; fresh empty home at
/// `/tmp/guest`). Returns the guest uid, or a negative errno. `LOGIN_AGENT`.
pub fn guest_login() -> i64 {
    unsafe { syscall3(SYS_GUEST_LOGIN, 0, 0, 0) }
}

/// Delete the guest's temporary home once its session has ended.
pub fn guest_wipe() -> i64 {
    unsafe { syscall3(SYS_GUEST_WIPE, 0, 0, 0) }
}

/// End the authenticated session (kernel terminates the session's apps).
/// Returns the number of processes ended, or a negative errno.
pub fn logout() -> i64 {
    unsafe { syscall3(SYS_LOGOUT, 0, 0, 0) }
}

/// Enumerate login accounts for the greeter's user selector. Returns `(uid,
/// username)` for each non-locked account (kernel caps at 64; we read up to 8).
/// Requires `LOGIN_AGENT` — returns empty for processes without it.
pub fn list_users() -> alloc::vec::Vec<(u32, alloc::string::String)> {
    const MAX: usize = 8;
    const REC: usize = 36; // u32 uid + [u8;32] name
    let mut buf = [0u8; MAX * REC];
    let n = unsafe { syscall3(SYS_LIST_USERS, buf.as_mut_ptr() as u64, MAX as u64, 0) };
    let mut out = alloc::vec::Vec::new();
    if n <= 0 {
        return out;
    }
    for i in 0..(n as usize).min(MAX) {
        let o = i * REC;
        let uid = u32::from_le_bytes([buf[o], buf[o + 1], buf[o + 2], buf[o + 3]]);
        let nb = &buf[o + 4..o + 36];
        let end = nb.iter().position(|&c| c == 0).unwrap_or(32);
        out.push((uid, alloc::string::String::from_utf8_lossy(&nb[..end]).into_owned()));
    }
    out
}

/// Power control: 0 = shut down, 1 = reboot. Does not return on success (the
/// machine powers off / resets). Requires `SYS_SHUTDOWN` (granted to the greeter).
pub fn power(action: u32) {
    unsafe { syscall3(SYS_POWER, action as u64, 0, 0) };
}

/// Query the current login session (who, if anyone, is logged in).
pub fn session_info() -> SessionInfo {
    let mut info = SessionInfo::zeroed();
    unsafe { syscall3(SYS_SESSION_INFO, &mut info as *mut SessionInfo as u64, 0, 0); }
    info
}

/// Read the process table entry at `index` into `info`. Returns 1 if present, 0
/// past the end, negative on error.
pub fn procinfo(index: u64, info: &mut ProcInfo) -> i64 {
    unsafe { syscall3(SYS_PROCINFO, index, info as *mut ProcInfo as u64, 0) }
}

/// Parent pid of process `pid` (one `procinfo` pass), or 0 if not found.
pub fn ppid_of(pid: u64) -> u64 {
    let mut info = ProcInfo::zeroed();
    let mut i = 0u64;
    while i < 1024 && procinfo(i, &mut info) == 1 {
        if info.pid == pid {
            return info.ppid;
        }
        i += 1;
    }
    0
}

/// Fill `out` with the service registry; returns the number of entries written.
pub fn svc_list(out: &mut [SvcInfo]) -> i64 {
    unsafe { syscall3(SYS_SVC_LIST, out.as_mut_ptr() as u64, out.len() as u64, 0) }
}

/// Control a service by name: action 0=stop 1=start 2=restart. Returns 0 / err.
pub fn svc_ctl(action: u64, name: &[u8]) -> i64 {
    unsafe { syscall3(SYS_SVC_CTL, action, name.as_ptr() as u64, name.len() as u64) }
}

/// Find the PID of a running process whose name *contains* `needle` (process
/// names are full paths, e.g. `/system/compositor`), or 0 if none.
pub fn find_pid_by_name(needle: &[u8]) -> u64 {
    let mut info = ProcInfo::zeroed();
    let mut i = 0u64;
    loop {
        match procinfo(i, &mut info) {
            1 => {
                let end = info.name.iter().position(|&c| c == 0).unwrap_or(info.name.len());
                if contains(&info.name[..end], needle) {
                    return info.pid;
                }
                i += 1;
            }
            _ => return 0,
        }
    }
}

/// True if `pid` is a live (visible) process.
pub fn process_alive(pid: u64) -> bool {
    let mut info = ProcInfo::zeroed();
    let mut i = 0u64;
    while i < 1024 && procinfo(i, &mut info) == 1 {
        if info.pid == pid {
            return true;
        }
        i += 1;
    }
    false
}

/// Push a real notification (title + body) into the desktop tray. ANY process
/// can call this — it doesn't need to own a window, or be a window-server
/// client at all; it just needs the compositor running. Resolves and caches
/// the compositor's pid on first use. Fire-and-forget: if no compositor is
/// found (or the send fails), the notification is silently dropped rather
/// than failing the caller's own work over a cosmetic side-effect.
pub fn notify(title: &str, body: &str) {
    static COMPOSITOR_PID: core::sync::atomic::AtomicU64 = core::sync::atomic::AtomicU64::new(0);
    use core::sync::atomic::Ordering;
    let mut pid = COMPOSITOR_PID.load(Ordering::Relaxed);
    if pid == 0 {
        pid = display_server_pid();
        if pid != 0 {
            COMPOSITOR_PID.store(pid, Ordering::Relaxed);
        }
    }
    if pid == 0 {
        return;
    }
    display_send_to(pid, crate::wsproto::notify(title, body).as_slice());
}

fn contains(hay: &[u8], needle: &[u8]) -> bool {
    if needle.is_empty() || needle.len() > hay.len() {
        return needle.is_empty();
    }
    hay.windows(needle.len()).any(|w| w == needle)
}

// ── Display modes (syscalls 312/313) ─────────────────────────────────────────

/// Modes the display can be switched to (current one flagged
/// `mikro_abi::DISPLAY_MODE_CURRENT`, the host's preferred one
/// `DISPLAY_MODE_PREFERRED`), smallest first. Empty if no display.
pub fn display_modes() -> alloc::vec::Vec<mikro_abi::DisplayMode> {
    let mut buf = [mikro_abi::DisplayMode::zeroed(); mikro_abi::DISPLAY_MODES_MAX];
    let n = unsafe { syscall3(SYS_DISPLAY_MODES, buf.as_mut_ptr() as u64, buf.len() as u64, 0) };
    if n <= 0 {
        return alloc::vec::Vec::new();
    }
    buf[..(n as usize).min(buf.len())].to_vec()
}

/// Bumped by every successful `set_display_mode` in this process; the
/// compositor loop compares it each frame to re-layout (see
/// `display_mode_gen`).
static MODE_GEN: core::sync::atomic::AtomicU32 = core::sync::atomic::AtomicU32::new(0);

/// Switch the display to `width`×`height` (one of `display_modes()`).
/// DISPLAY_SERVER-gated, i.e. callable from inside the compositor process —
/// the in-process Settings window. The compositor notices on its next frame
/// (`display_mode_gen`), re-maps the framebuffer, re-lays-out the desktop
/// (wallpaper, windows clamped into the new work area, shelf) and persists
/// the mode in `DesktopConfig` so it is restored at the next boot.
/// Returns false if the kernel refused (unknown mode, no permission).
pub fn set_display_mode(width: u32, height: u32) -> bool {
    let r = unsafe { syscall3(SYS_DISPLAY_SET_MODE, width as u64, height as u64, 0) };
    if r >= 0 {
        MODE_GEN.fetch_add(1, core::sync::atomic::Ordering::Relaxed);
        true
    } else {
        false
    }
}

/// Generation counter of in-process `set_display_mode` calls.
pub fn display_mode_gen() -> u32 {
    MODE_GEN.load(core::sync::atomic::Ordering::Relaxed)
}

/// Ask the compositor to show `shape` (`wsproto::CURSOR_*`) while the pointer
/// is over window `window_id`'s content. Send on change only.
pub fn set_cursor_shape(fallback_pid: u64, window_id: u32, shape: u8) -> i64 {
    display_send_to(fallback_pid, crate::wsproto::cursor(window_id, shape).as_slice())
}

/// Remembers the pointer shape an app last asked for, so it can call
/// [`PointerShape::set`] on every pointer move and only changes go over the
/// wire. Typical use: `I-beam` while hovering an editable text field,
/// the arrow otherwise.
pub struct PointerShape {
    last: u8,
}

impl PointerShape {
    pub const fn new() -> PointerShape {
        PointerShape { last: crate::wsproto::CURSOR_ARROW }
    }
    /// Request `shape` (`wsproto::CURSOR_*`) for `window_id` if it differs
    /// from the last request. Returns true when a message was sent.
    pub fn set(&mut self, fallback_pid: u64, window_id: u32, shape: u8) -> bool {
        if shape == self.last {
            return false;
        }
        self.last = shape;
        let _ = set_cursor_shape(fallback_pid, window_id, shape);
        true
    }
    /// I-beam when `over_text`, else the arrow.
    pub fn text_if(&mut self, fallback_pid: u64, window_id: u32, over_text: bool) -> bool {
        let s = if over_text { crate::wsproto::CURSOR_TEXT } else { crate::wsproto::CURSOR_ARROW };
        self.set(fallback_pid, window_id, s)
    }
    /// The last requested shape.
    pub fn current(&self) -> u8 {
        self.last
    }
    /// Forget the last request (e.g. after a reconnect: the server lost it),
    /// so the next `set` re-sends.
    pub fn reset(&mut self) {
        self.last = 0xFF;
    }
}

/// The wire shape (`wsproto::CURSOR_*`) for a toolkit cursor hint.
pub fn cursor_wire(k: crate::widget::CursorKind) -> u8 {
    use crate::widget::CursorKind as K;
    use crate::wsproto as w;
    match k {
        K::Default => w::CURSOR_ARROW,
        K::Pointer => w::CURSOR_POINTER,
        K::Text => w::CURSOR_TEXT,
        K::ResizeNS => w::CURSOR_RESIZE_NS,
        K::ResizeEW => w::CURSOR_RESIZE_EW,
        K::ResizeNWSE => w::CURSOR_RESIZE_NWSE,
        K::ResizeNESW => w::CURSOR_RESIZE_NESW,
        K::Crosshair => w::CURSOR_CROSSHAIR,
    }
}

// ── User accounts (create / delete / avatars) ──
//
// Kernel syscalls 320–324 (see `mikro_abi::SYS_USER_*`). Admin-only actions
// are authorised in the kernel: root, an Admin-role process, or the
// compositor (in-process Settings) while an Admin-role user is logged in.

/// Create a user (admin only). `admin` grants the Admin role. 0 or -errno:
/// -EINVAL bad name (1–31 of `a-z 0-9 _ -`, starting with a letter, not
/// reserved) or password (6–128 chars), -EEXIST taken, -EPERM not an admin,
/// -EDQUOT account table full (64 accounts).
pub fn user_create(name: &str, password: &str, admin: bool) -> i64 {
    unsafe {
        syscall5(
            SYS_USER_CREATE,
            name.as_ptr() as u64, name.len() as u64,
            password.as_ptr() as u64, password.len() as u64,
            if admin { USER_CREATE_ADMIN } else { 0 },
        )
    }
}

/// Delete a user account (admin only; never root, never the logged-in user).
/// 0 or -errno: -ENOENT no such user, -EPERM denied / system account, -EBUSY
/// it is the logged-in user. The home folder is left on disk.
pub fn user_delete(name: &str) -> i64 {
    unsafe { syscall3(SYS_USER_DELETE, name.as_ptr() as u64, name.len() as u64, 0) }
}

/// Set a user's avatar (a PNG, ≤ 256 KiB; yourself, or anyone if admin). An
/// empty `png` removes the avatar. The kernel checks the PNG structure (IHDR,
/// chunk layout, IEND) and caps it at 1024×1024 px — downscale first (e.g. to
/// 256×256). 0 or -errno: -EINVAL not a sane PNG / too many pixels, -E2BIG
/// over 256 KiB, -ENOENT no such user, -EPERM denied.
pub fn user_set_avatar(name: &str, png: &[u8]) -> i64 {
    unsafe {
        syscall5(
            SYS_USER_SET_AVATAR,
            name.as_ptr() as u64, name.len() as u64,
            png.as_ptr() as u64, png.len() as u64,
            0,
        )
    }
}

/// A user's avatar PNG bytes, if one is set (readable pre-login by the greeter).
pub fn user_avatar(name: &str) -> Option<alloc::vec::Vec<u8>> {
    let n = unsafe { syscall5(SYS_USER_GET_AVATAR, name.as_ptr() as u64, name.len() as u64, 0, 0, 0) };
    if n <= 0 || n as usize > USER_AVATAR_MAX {
        return None;
    }
    let mut buf = alloc::vec![0u8; n as usize];
    let got = unsafe {
        syscall5(
            SYS_USER_GET_AVATAR,
            name.as_ptr() as u64, name.len() as u64,
            buf.as_mut_ptr() as u64, buf.len() as u64,
            0,
        )
    };
    // The avatar may have been replaced between the two calls: a larger one
    // is not copied (got > cap), so treat any mismatch as "try again later".
    if got <= 0 || got as usize != buf.len() {
        return None;
    }
    Some(buf)
}

/// One account as reported by `user_accounts()`.
#[derive(Clone, Debug)]
pub struct UserAccount {
    pub uid: u32,
    pub gid: u32,
    /// 0 guest, 1 user, 2 admin, 3 root.
    pub role: u8,
    pub name: alloc::string::String,
    pub locked: bool,
    pub has_password: bool,
    pub has_avatar: bool,
    /// The account of the current authenticated session.
    pub current: bool,
    /// Built-in account that cannot be deleted (root).
    pub system: bool,
}

impl UserAccount {
    /// Admin or root role.
    pub fn is_admin(&self) -> bool {
        self.role >= 2
    }
}

/// Every account (locked ones included) with role and flags — for a Users
/// settings page. Callable from the compositor, the greeter, or any process
/// running as a real account; empty on error.
pub fn user_accounts() -> alloc::vec::Vec<UserAccount> {
    const MAX: usize = 64;
    let mut buf = alloc::vec![0u8; MAX * USER_REC_LEN];
    let n = unsafe { syscall3(SYS_USER_LIST, buf.as_mut_ptr() as u64, MAX as u64, 0) };
    let mut out = alloc::vec::Vec::new();
    if n <= 0 {
        return out;
    }
    for rec in buf.chunks_exact(USER_REC_LEN).take((n as usize).min(MAX)) {
        let uid = u32::from_le_bytes([rec[0], rec[1], rec[2], rec[3]]);
        let gid = u32::from_le_bytes([rec[4], rec[5], rec[6], rec[7]]);
        let role = rec[8];
        let flags = rec[9];
        let nb = &rec[12..44];
        let end = nb.iter().position(|&c| c == 0).unwrap_or(32);
        out.push(UserAccount {
            uid,
            gid,
            role,
            name: alloc::string::String::from_utf8_lossy(&nb[..end]).into_owned(),
            locked: flags & USER_FLAG_LOCKED != 0,
            has_password: flags & USER_FLAG_HAS_PASSWORD != 0,
            has_avatar: flags & USER_FLAG_HAS_AVATAR != 0,
            current: flags & USER_FLAG_CURRENT != 0,
            system: flags & USER_FLAG_SYSTEM != 0,
        });
    }
    out
}

/// The `acct.err_*` i18n key describing a failed `user_create` /
/// `user_delete` / `user_set_avatar` result (pass the negative return value;
/// `set_avatar` selects the avatar-specific reading of -EINVAL).
pub fn user_error_key(code: i64, set_avatar: bool) -> &'static str {
    match code {
        -1 => "acct.err_denied",            // EPERM
        -2 => "acct.err_not_found",         // ENOENT
        -7 => "acct.err_avatar_too_big",    // E2BIG
        -16 => "acct.err_in_use",           // EBUSY
        -17 => "acct.err_exists",           // EEXIST
        -22 if set_avatar => "acct.err_avatar_invalid",
        -22 => "acct.err_invalid",          // EINVAL
        -122 => "acct.err_full",            // EDQUOT
        _ => "acct.err_failed",
    }
}

// ── Camera ──────────────────────────────────────────────────────────────────
// USB (UVC) camera syscalls 330-333 — see `mikro_abi::SYS_CAMERA_*` and the
// kernel's `syscall::camera`. Only processes of the logged-in session may use
// them; one client streams at a time.

/// The attached camera (`present == 0` when none). Also lets the kernel
/// enumerate a camera that was plugged in after boot. Negative = error
/// (EACCES outside the session).
pub fn camera_info(out: &mut mikro_abi::CameraInfo) -> i64 {
    unsafe { syscall3(mikro_abi::SYS_CAMERA_INFO, out as *mut mikro_abi::CameraInfo as u64, 0, 0) }
}

/// Start streaming (0 = ok; -EBUSY another app streams, -ENXIO no camera,
/// -EIO device failure, -ENOMEM).
pub fn camera_start() -> i64 {
    unsafe { syscall3(mikro_abi::SYS_CAMERA_START, 0, 0, 0) }
}

/// Copy the newest complete frame into `buf`: its byte count, 0 if there is
/// no new frame yet, -EMSGSIZE if `buf` is too small (`meta.bytes` = needed
/// size), -ENOTCONN if this process isn't streaming (stopped by the driver
/// after ~5 s without calls, or the camera was unplugged). Call at least
/// every second to keep the stream alive.
pub fn camera_frame(buf: &mut [u8], meta: &mut mikro_abi::CameraFrameMeta) -> i64 {
    unsafe {
        syscall3(
            mikro_abi::SYS_CAMERA_FRAME,
            buf.as_mut_ptr() as u64,
            buf.len() as u64,
            meta as *mut mikro_abi::CameraFrameMeta as u64,
        )
    }
}

/// Stop this process's stream.
pub fn camera_stop() -> i64 {
    unsafe { syscall3(mikro_abi::SYS_CAMERA_STOP, 0, 0, 0) }
}

// ── System information ──────────────────────────────────────────────────────
// Read-only hardware / kernel snapshots (syscalls 350-356, `mikro_abi::Hw*`;
// kernel side: `syscall::hwinfo`). Ungated. List calls return the records
// written (a negative errno on failure, then the Vec is empty).

/// CPU identity, feature words, caches, TSC frequency.
pub fn hw_cpu() -> mikro_abi::HwCpuInfo {
    let mut out = mikro_abi::HwCpuInfo::zeroed();
    unsafe { syscall3(mikro_abi::SYS_HW_CPU, &mut out as *mut _ as u64, 0, 0) };
    out
}

/// Every PCI function.
pub fn hw_pci() -> alloc::vec::Vec<mikro_abi::HwPciDev> {
    let mut v = alloc::vec![mikro_abi::HwPciDev::zeroed(); 128];
    let n = unsafe { syscall3(mikro_abi::SYS_HW_PCI, v.as_mut_ptr() as u64, v.len() as u64, 0) };
    v.truncate(n.max(0) as usize);
    v
}

/// USB devices on the xHCI root ports.
pub fn hw_usb() -> alloc::vec::Vec<mikro_abi::HwUsbDev> {
    let mut v = alloc::vec![mikro_abi::HwUsbDev::zeroed(); 32];
    let n = unsafe { syscall3(mikro_abi::SYS_HW_USB, v.as_mut_ptr() as u64, v.len() as u64, 0) };
    v.truncate(n.max(0) as usize);
    v
}

/// ACPI summary and table list.
pub fn hw_firmware() -> mikro_abi::HwFirmwareInfo {
    let mut out = mikro_abi::HwFirmwareInfo::zeroed();
    unsafe { syscall3(mikro_abi::SYS_HW_FIRMWARE, &mut out as *mut _ as u64, 0, 0) };
    out
}

/// Kernel version, uptime and the security features in force.
pub fn hw_kernel() -> mikro_abi::HwKernelInfo {
    let mut out = mikro_abi::HwKernelInfo::zeroed();
    unsafe { syscall3(mikro_abi::SYS_HW_KERNEL, &mut out as *mut _ as u64, 0, 0) };
    out
}

/// Display backend, audio, battery, USB controller.
pub fn hw_devices() -> mikro_abi::HwDevicesInfo {
    let mut out = mikro_abi::HwDevicesInfo::zeroed();
    unsafe { syscall3(mikro_abi::SYS_HW_DEVICES, &mut out as *mut _ as u64, 0, 0) };
    out
}

/// Network interfaces (name, MAC, IPv4 configuration, link state).
pub fn hw_net() -> alloc::vec::Vec<mikro_abi::HwNetIf> {
    let mut v = alloc::vec![mikro_abi::HwNetIf::zeroed(); 16];
    let n = unsafe { syscall3(mikro_abi::SYS_HW_NET, v.as_mut_ptr() as u64, v.len() as u64, 0) };
    v.truncate(n.max(0) as usize);
    v
}

// ── Disks & volumes ──
// Disk Utility (`apps/gui/diskutil`), syscalls 340-346; see
// `kernel::syscall::disks` for the safety rules (admin-only, never the system
// disk, never a mounted / busy device).

/// Every disk, then its partitions / volumes.
pub fn disk_list() -> alloc::vec::Vec<mikro_abi::DiskEntry> {
    let mut v = alloc::vec![mikro_abi::DiskEntry::zeroed(); 64];
    let n = unsafe { syscall3(mikro_abi::SYS_DISK_LIST, v.as_mut_ptr() as u64, v.len() as u64, 0) };
    v.truncate(n.max(0) as usize);
    v
}

fn disk_cstr(s: &str) -> alloc::vec::Vec<u8> {
    let mut v = alloc::vec::Vec::with_capacity(s.len() + 1);
    v.extend_from_slice(s.as_bytes());
    v.push(0);
    v
}

/// Mount the FAT volume on `dev` read-only at /Volumes/<label>. 0 or -errno.
pub fn disk_mount(dev: &str) -> i64 {
    let d = disk_cstr(dev);
    unsafe { syscall3(mikro_abi::SYS_DISK_MOUNT, d.as_ptr() as u64, 0, 0) }
}

/// Unmount the volume mounted from `dev` (admin). 0 or -errno (EBUSY in use).
pub fn disk_unmount(dev: &str) -> i64 {
    let d = disk_cstr(dev);
    unsafe { syscall3(mikro_abi::SYS_DISK_UNMOUNT, d.as_ptr() as u64, 0, 0) }
}

/// Start erasing `dev` as FAT (`fs` = DISK_FS_FAT16 / DISK_FS_FAT32 / 0 auto)
/// named `label`; drive it with `disk_job`. 0 or -errno.
pub fn disk_format(dev: &str, label: &str, fs: u32) -> i64 {
    let (d, l) = (disk_cstr(dev), disk_cstr(label));
    unsafe { syscall3(mikro_abi::SYS_DISK_FORMAT, d.as_ptr() as u64, l.as_ptr() as u64, fs as u64) }
}

/// New GPT on whole disk `dev` with `names.len()` (1-4) equal partitions.
/// Returns the partition count or -errno.
pub fn disk_partition(dev: &str, names: &[&str]) -> i64 {
    let d = disk_cstr(dev);
    let mut buf = [0u8; 160];
    let mut o = 0;
    for n in names {
        let b = n.as_bytes();
        let k = b.len().min(39).min(buf.len().saturating_sub(o + 1));
        buf[o..o + k].copy_from_slice(&b[..k]);
        o += k + 1;
    }
    unsafe { syscall3(mikro_abi::SYS_DISK_PARTITION, d.as_ptr() as u64, names.len() as u64, buf.as_ptr() as u64) }
}

/// One step of this process's format job: `DISK_JOB_NONE / RUNNING / DONE`.
pub fn disk_job(out: &mut mikro_abi::DiskJobInfo) -> i64 {
    unsafe { syscall3(mikro_abi::SYS_DISK_JOB, out as *mut _ as u64, 0, 0) }
}

/// Usage of the Data volume (fsd), if fsd reports it.
pub fn disk_data_usage() -> Option<mikro_abi::StatFs> {
    let mut st = mikro_abi::StatFs::zeroed();
    let r = unsafe { syscall3(mikro_abi::SYS_DISK_DATA_USAGE, &mut st as *mut _ as u64, 0, 0) };
    if r >= 0 { Some(st) } else { None }
}

// ── Image clipboard ──────────────────────────────────────────────────────────
// The global clipboard's current clip is typed: text (`clip_set` / `clip_get`)
// or a PNG image (below). One current clip — copying text drops the image and
// vice versa. Higher-level helpers: `widget::clipboard::clip_write_image` /
// `clip_read_image` / `clip_format`.

pub use mikro_abi::{ClipInfo, CLIP_FMT_IMAGE, CLIP_FMT_NONE, CLIP_FMT_TEXT, CLIP_IMAGE_MAX};

/// Make the PNG `png` the current clip. Returns its length, or -EINVAL (not a
/// PNG) / -E2BIG (over `CLIP_IMAGE_MAX`). An empty slice clears the clipboard.
pub fn clip_set_image(png: &[u8]) -> i64 {
    unsafe { syscall3(mikro_abi::SYS_CLIP_SET_IMAGE, png.as_ptr() as u64, png.len() as u64, 0) }
}

/// Copy the current image clip's PNG into `out` if it fits. Returns the PNG
/// length (0 = the current clip is not an image); pass an empty slice to probe.
pub fn clip_get_image(out: &mut [u8]) -> i64 {
    unsafe { syscall3(mikro_abi::SYS_CLIP_GET_IMAGE, out.as_mut_ptr() as u64, out.len() as u64, 0) }
}

/// The current clip's format (`CLIP_FMT_*`), filling `info`.
pub fn clip_info(info: &mut ClipInfo) -> i64 {
    unsafe { syscall3(mikro_abi::SYS_CLIP_INFO, info as *mut ClipInfo as u64, 0, 0) }
}
