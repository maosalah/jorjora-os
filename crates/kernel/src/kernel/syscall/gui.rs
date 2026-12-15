//! GUI-facing syscalls: framebuffer, input, and the GUI terminal bridge.
//!
//! Two roles. The **compositor** owns the screen via the framebuffer syscalls
//! (`fb_info`/`fb_fill`/`fb_blit`/`fb_map`/`fb_present`/`mem_commit`) and drains
//! input (`input_poll`/`kbd_poll`). The **GUI terminal** runs commands through the
//! kernel shell (`shell_exec`/`shell_interactive`/`shell_key`) and spawns captured
//! ELF children (`term_spawn`/`term_poll`/`term_input`) whose output is buffered in
//! `syscall::terminal`. `resolve_program` maps a command line to an executable path
//! for `term_spawn`.

use alloc::format;
use alloc::string::String;
use alloc::vec::Vec;
use x86_64::PhysAddr;

use crate::kernel::scheduler::ProcessId;
use crate::kernel::security::Capability;
use crate::servers::filesystem::FILESYSTEM;

use super::abi::{SyscallError, SyscallResult, MAX_IO_SIZE};
use super::copy::*;
use super::path::{inherit_process_cwd, resolve_path};
use super::terminal::*;
use super::{fs_error_to_syscall, sandbox_check};

// ── marshaling structs ────────────────────────────────────────────────────────
// Wire layouts now live in the shared ABI crate (single source of truth).
use mikro_abi::{BatteryInfo as SysBatteryInfo, FbInfo as SysFbInfo, FbMap as SysFbMap, InputState as SysInputState};

pub(super) fn sys_fb_info(pid: ProcessId, out_ptr: u64) -> SyscallResult {
    use crate::drivers::framebuffer as fb;
    if !fb::is_active() {
        return Err(SyscallError::ENXIO);
    }
    let info = SysFbInfo {
        width: fb::width(),
        height: fb::height(),
        pitch: fb::pitch(),
        bpp: 32,
    };
    copy_object_to_user(pid, out_ptr, &info)?;
    Ok(0)
}

/// Fill a screen rectangle with a 0xRRGGBB color. The primitive a userspace
/// compositor composes a desktop from. (Display output is not yet capability-
/// gated — a follow-up should restrict it to the compositor.)
pub(super) fn sys_fb_fill(pid: ProcessId, x: u64, y: u64, w: u64, h: u64, color: u64) -> SyscallResult {
    crate::kernel::security::check_permission(pid, Capability::DISPLAY_SERVER)?;
    use crate::drivers::framebuffer as fb;
    if !fb::is_active() {
        return Err(SyscallError::ENXIO);
    }
    fb::fill_rect(x as u32, y as u32, w as u32, h as u32, color as u32);
    fb::flush(x as u32, y as u32, w as u32, h as u32);
    Ok(0)
}

/// Blit a tightly-packed user pixel buffer (`w*h` u32s) to (x, y). Used for text
/// glyphs and icons. Bounded to keep the copy small.
pub(super) fn sys_fb_blit(pid: ProcessId, buf: u64, x: u64, y: u64, w: u64, h: u64) -> SyscallResult {
    crate::kernel::security::check_permission(pid, Capability::DISPLAY_SERVER)?;
    use crate::drivers::framebuffer as fb;
    if !fb::is_active() {
        return Err(SyscallError::ENXIO);
    }
    let count = (w as usize).saturating_mul(h as usize);
    if count == 0 || count > 512 * 512 {
        return Err(SyscallError::EINVAL);
    }
    let bytes = copy_from_user(pid, buf, count * 4, 512 * 512 * 4)?;
    // Reinterpret the byte buffer as u32 pixels.
    let pixels = unsafe {
        core::slice::from_raw_parts(bytes.as_ptr() as *const u32, count)
    };
    fb::blit(x as u32, y as u32, w as u32, h as u32, pixels);
    fb::flush(x as u32, y as u32, w as u32, h as u32);
    Ok(0)
}

/// Map the linear framebuffer into the caller's address space and return its
/// Eagerly commit (map+zero) every demand-zero page in `[ptr, ptr+len)` for the
/// caller in ONE syscall, instead of taking a separate page-fault trap per page
/// on first touch. Returns the number of pages committed. Pages that are already
/// present, or not demand-zero markers, are simply skipped. Big spawn-latency win
/// for large buffers (e.g. a GUI backbuffer) — turns ~hundreds of fault traps
/// into a single call.
/// Cap on a single `mem_commit` request: the loop faults in one page per 4 KiB,
/// so an unbounded `len` is a kernel-CPU DoS. 16 MiB (4096 pages) is far more than
/// any real backbuffer pre-fault needs in one call; larger ranges just loop.
const MAX_MEM_COMMIT_PER_CALL: u64 = 16 * 1024 * 1024;

pub(super) fn sys_mem_commit(pid: ProcessId, ptr: u64, len: u64) -> SyscallResult {
    if len == 0 {
        return Ok(0);
    }
    if len > MAX_MEM_COMMIT_PER_CALL {
        return Err(SyscallError::EINVAL);
    }
    if !is_user_range(ptr, len as usize) {
        return Err(SyscallError::EFAULT);
    }
    let pml4_phys = {
        let pm = crate::kernel::process::PROCESS_MANAGER.lock();
        pm.get_process(pid)
            .map(|p| p.page_table_phys)
            .ok_or(SyscallError::ESRCH)?
    };
    if pml4_phys == 0 {
        return Err(SyscallError::EFAULT);
    }
    let pml4 = PhysAddr::new(pml4_phys);
    let end = ptr.saturating_add(len);
    let mut page = ptr & !0xfff;
    let mut committed = 0i64;
    while page < end {
        if crate::kernel::memory::try_demand_zero(pml4, page, false) {
            committed += 1;
        }
        page = page.saturating_add(0x1000);
    }
    Ok(committed)
}

/// user pointer + geometry in `*out_ptr` (a `SysFbMap`). The compositor then
/// presents by `memcpy`-ing its backbuffer straight into the framebuffer — no
/// per-frame syscall, no kernel-side allocation or copy (the old `fb_present`
/// path allocates a multi-MB buffer and copies user→kernel→fb every frame).
/// Like the first `fb_present`, this hands display ownership to the caller so the
/// kernel stops drawing its own cursor.
/// A dedicated, isolated user VA window for the mapped framebuffer — far from
/// the ELF image/heap (low), the mmap area (0x7F00…) and the stack (0x7FFF…).
/// Sized for the largest mode (`display_set_mode` re-maps it in place).
const FB_USER_BASE: u64 = 0x0000_6000_0000_0000;

pub(super) fn sys_fb_map(pid: ProcessId, out_ptr: u64) -> SyscallResult {
    crate::kernel::security::check_permission(pid, Capability::DISPLAY_SERVER)?;
    use crate::drivers::framebuffer as fb;
    if !fb::is_active() {
        return Err(SyscallError::ENXIO);
    }
    let phys = fb::phys_base();
    let bytes = fb::size_bytes();
    if phys == 0 || bytes == 0 {
        return Err(SyscallError::ENXIO);
    }

    // The process's private PML4 to map into.
    let pml4_phys = {
        let pm = crate::kernel::process::PROCESS_MANAGER.lock();
        pm.get_process(pid)
            .map(|p| p.page_table_phys)
            .ok_or(SyscallError::ESRCH)?
    };
    if pml4_phys == 0 {
        return Err(SyscallError::EFAULT);
    }

    let pages_bytes = (bytes + 0xFFF) & !0xFFF;

    crate::kernel::memory::map_physical_in_pml4(PhysAddr::new(pml4_phys), FB_USER_BASE, phys, pages_bytes)
        .map_err(|_| SyscallError::ENOMEM)?;

    crate::drivers::mouse::set_graphics_owner(true);

    let info = SysFbMap {
        ptr: FB_USER_BASE,
        width: fb::width(),
        height: fb::height(),
        pitch: fb::pitch(),
        bpp: 32,
    };
    copy_object_to_user(pid, out_ptr, &info)?;
    Ok(0)
}

/// Present a full (up to screen-sized) RGBA backbuffer to the framebuffer in one
/// copy. This is the double-buffered compositor's fast path (one validated copy
/// per frame instead of many small blits). The first present also tells the
/// kernel a userspace owner now drives the display, so the kernel stops drawing
/// its own mouse cursor (the compositor composites the cursor itself).
pub(super) fn sys_fb_present(pid: ProcessId, buf: u64, x: u64, y: u64, w: u64, h: u64) -> SyscallResult {
    crate::kernel::security::check_permission(pid, Capability::DISPLAY_SERVER)?;
    use crate::drivers::framebuffer as fb;
    if !fb::is_active() {
        return Err(SyscallError::ENXIO);
    }
    let fb_pixels = (fb::width() as usize).saturating_mul(fb::height() as usize);
    let count = (w as usize).saturating_mul(h as usize);
    if count == 0 || count > fb_pixels {
        return Err(SyscallError::EINVAL);
    }
    crate::drivers::mouse::set_graphics_owner(true);
    let bytes = copy_from_user(pid, buf, count * 4, fb_pixels * 4)?;
    let pixels = unsafe {
        core::slice::from_raw_parts(bytes.as_ptr() as *const u32, count)
    };
    fb::blit(x as u32, y as u32, w as u32, h as u32, pixels);
    fb::flush(x as u32, y as u32, w as u32, h as u32);
    Ok(0)
}

/// Tell the display backend that rect (x, y, w, h) — already written by the
/// caller into the `fb_map`-mapped buffer — just changed. This is the piece
/// `fb_map`'s zero-syscall memcpy path can't do on its own: the kernel has no
/// way to observe a raw memcpy into mapped memory, so the mapped-fb compositor
/// calls this explicitly after every present. A no-op (but still Ok) under the
/// BGA backend, so callers never need to know which backend is live.
pub(super) fn sys_fb_flush(pid: ProcessId, x: u64, y: u64, w: u64, h: u64) -> SyscallResult {
    crate::kernel::security::check_permission(pid, Capability::DISPLAY_SERVER)?;
    use crate::drivers::framebuffer as fb;
    if !fb::is_active() {
        return Err(SyscallError::ENXIO);
    }
    fb::flush(x as u32, y as u32, w as u32, h as u32);
    Ok(0)
}

/// List the modes the active display backend can set into a user array of
/// `DisplayMode` (at most `max`). Returns the record count. Ungated.
pub(super) fn sys_display_modes(pid: ProcessId, buf: u64, max: u64) -> SyscallResult {
    use crate::drivers::framebuffer as fb;
    if !fb::is_active() {
        return Err(SyscallError::ENXIO);
    }
    let modes = fb::modes();
    let n = modes.len().min(max as usize).min(mikro_abi::DISPLAY_MODES_MAX);
    for (i, m) in modes.iter().take(n).enumerate() {
        let rec = mikro_abi::DisplayMode { width: m.0, height: m.1, refresh_hz: 60, flags: m.2 };
        let at = buf
            .checked_add((i * core::mem::size_of::<mikro_abi::DisplayMode>()) as u64)
            .ok_or(SyscallError::EFAULT)?;
        copy_object_to_user(pid, at, &rec)?;
    }
    Ok(n as i64)
}

/// Switch the display mode and re-point the caller's `fb_map` window at the
/// new pixel buffer (same user VA, `FB_USER_BASE`), so the compositor can keep
/// presenting with a plain memcpy. `DISPLAY_SERVER`-gated.
pub(super) fn sys_display_set_mode(pid: ProcessId, w: u64, h: u64) -> SyscallResult {
    crate::kernel::security::check_permission(pid, Capability::DISPLAY_SERVER)?;
    use crate::drivers::framebuffer as fb;
    if !fb::is_active() {
        return Err(SyscallError::ENXIO);
    }
    if w == 0 || h == 0 || w > 8192 || h > 8192 {
        return Err(SyscallError::EINVAL);
    }
    if !fb::modes().iter().any(|m| m.0 as u64 == w && m.1 as u64 == h) {
        return Err(SyscallError::EINVAL);
    }
    if !fb::set_mode(w as u32, h as u32) {
        return Err(SyscallError::EIO);
    }
    // Re-map the caller's framebuffer window onto the (possibly moved/grown)
    // buffer. `map_physical_in_pml4` overwrites the leaves in place; the caller
    // is the current address space, so a full TLB flush makes it visible.
    let pml4_phys = {
        let pm = crate::kernel::process::PROCESS_MANAGER.lock();
        pm.get_process(pid).map(|p| p.page_table_phys).ok_or(SyscallError::ESRCH)?
    };
    if pml4_phys != 0 {
        let bytes = (fb::size_bytes() + 0xFFF) & !0xFFF;
        if crate::kernel::memory::map_physical_in_pml4(PhysAddr::new(pml4_phys), FB_USER_BASE, fb::phys_base(), bytes).is_err() {
            return Err(SyscallError::ENOMEM);
        }
        x86_64::instructions::tlb::flush_all();
    }
    crate::serial_println!("[fb] display mode set to {}x{} by pid {}", w, h, pid);
    Ok(0)
}

/// Battery presence (see `drivers::battery` for exactly what's detected and
/// what isn't — this is a best-effort ACPI SBST check, not a live gauge).
/// Not capability-gated: it's read-only system info, same posture as
/// `fb_info`.
pub(super) fn sys_battery_info(pid: ProcessId, out_ptr: u64) -> SyscallResult {
    let info = SysBatteryInfo { present: crate::drivers::battery::present() as u32 };
    copy_object_to_user(pid, out_ptr, &info)?;
    Ok(0)
}

/// Cap on a WAV file `audio_play` will accept: short UI feedback clips (a
/// click, a notification chime) are at most tens/low hundreds of KiB even
/// uncompressed at 48 kHz; 2 MiB is generous headroom while still bounding
/// the copy from a hostile/buggy caller.
const MAX_AUDIO_PLAY_BYTES: u64 = 2 * 1024 * 1024;

/// Decode a WAV file and play its PCM (see `drivers::ac97` and
/// `mikro_audio` for exactly what's supported: 48 kHz/16-bit/stereo PCM
/// only, one voice, fire-and-forget — a new call preempts whatever is
/// currently playing rather than mixing or queuing). `DISPLAY_SERVER`-gated.
pub(super) fn sys_audio_play(pid: ProcessId, buf_ptr: u64, len: u64) -> SyscallResult {
    // The compositor is the sound broker (apps reach it via NOTIFY): direct
    // device access would let any process mute/spam the codec and drive a
    // multi-MiB copy + DMA allocation per call.
    crate::kernel::security::check_permission(pid, Capability::DISPLAY_SERVER)?;
    if len == 0 || len > MAX_AUDIO_PLAY_BYTES {
        return Err(SyscallError::EINVAL);
    }
    if !crate::drivers::ac97::is_active() {
        return Err(SyscallError::ENXIO);
    }
    let bytes = copy_from_user(pid, buf_ptr, len as usize, MAX_AUDIO_PLAY_BYTES as usize)?;
    let pcm = mikro_audio::decode(&bytes).map_err(|_| SyscallError::EINVAL)?;
    if !pcm.is_ac97_native() {
        return Err(SyscallError::EINVAL);
    }
    if crate::drivers::ac97::play(&pcm.data) {
        Ok(0)
    } else {
        Err(SyscallError::EIO)
    }
}

/// Set the system-wide PCM output volume (see `drivers::ac97::set_volume`).
/// Not capability-gated, same posture as `sys_audio_play`.
pub(super) fn sys_audio_volume(pid: ProcessId, percent: u64) -> SyscallResult {
    crate::kernel::security::check_permission(pid, Capability::DISPLAY_SERVER)?;
    if !crate::drivers::ac97::is_active() {
        return Err(SyscallError::ENXIO);
    }
    crate::drivers::ac97::set_volume(percent.min(100) as u8);
    Ok(0)
}

/// Poll the current input state (mouse position + buttons) into a user
/// `InputState`. The cursor itself is rendered by the kernel; this lets a
/// userspace compositor react to movement/clicks (focus, drag, dock launch).
pub(super) fn sys_input_poll(pid: ProcessId, out_ptr: u64) -> SyscallResult {
    crate::kernel::security::check_permission(pid, Capability::INPUT_SERVER)?;
    use crate::drivers::keyboard;
    use crate::drivers::mouse;
    let m = keyboard::get_modifiers();
    let modifiers = (m.shift as u32) | ((m.ctrl as u32) << 1) | ((m.alt as u32) << 2);
    // Level state in bits 0..2, plus the press/release edges latched since the
    // previous poll (see `mikro_abi::INPUT_PRESSED_SHIFT`) so a click shorter
    // than one compositor frame is still delivered.
    let (down, up) = mouse::take_button_edges();
    let state = SysInputState {
        mouse_x: mouse::cursor_x(),
        mouse_y: mouse::cursor_y(),
        buttons: mouse::buttons() as u32
            | ((down as u32) << mikro_abi::INPUT_PRESSED_SHIFT)
            | ((up as u32) << mikro_abi::INPUT_RELEASED_SHIFT),
        wheel: mouse::take_wheel(),
        modifiers,
    };
    copy_object_to_user(pid, out_ptr, &state)?;
    Ok(0)
}

/// Set the cursor speed multiplier, 25..400 (%). See `drivers::mouse::set_speed`.
pub(super) fn sys_mouse_set_speed(pid: ProcessId, percent: u64) -> SyscallResult {
    crate::kernel::security::check_permission(pid, Capability::INPUT_SERVER)?;
    crate::drivers::mouse::set_speed(percent as i32);
    Ok(0)
}

/// Set the keyboard auto-repeat rate/delay. See `drivers::keyboard::set_typematic`.
pub(super) fn sys_kbd_set_typematic(pid: ProcessId, rate: u64, delay: u64) -> SyscallResult {
    crate::kernel::security::check_permission(pid, Capability::INPUT_SERVER)?;
    crate::drivers::keyboard::set_typematic(rate as u8, delay as u8);
    Ok(0)
}

/// Set mouse button behavior. See `drivers::mouse::set_swap_buttons` /
/// `set_ctrl_click_right`.
pub(super) fn sys_mouse_set_buttons(pid: ProcessId, swap: u64, ctrl_click_right: u64) -> SyscallResult {
    crate::kernel::security::check_permission(pid, Capability::INPUT_SERVER)?;
    crate::drivers::mouse::set_swap_buttons(swap != 0);
    crate::drivers::mouse::set_ctrl_click_right(ctrl_click_right != 0);
    Ok(0)
}

/// Set scroll-wheel speed/direction. See `drivers::mouse::set_scroll_speed` /
/// `set_scroll_natural`.
pub(super) fn sys_mouse_set_scroll(pid: ProcessId, percent: u64, natural: u64) -> SyscallResult {
    crate::kernel::security::check_permission(pid, Capability::INPUT_SERVER)?;
    crate::drivers::mouse::set_scroll_speed(percent as i32);
    crate::drivers::mouse::set_scroll_natural(natural != 0);
    Ok(0)
}

/// Drain pending keyboard bytes (UTF-8) into the user buffer; returns the count.
/// Non-blocking — the GUI compositor polls this each frame. Bytes arrive here
/// (instead of the kernel shell) whenever a userspace compositor owns the display.
pub(super) fn sys_kbd_poll(pid: ProcessId, buf: u64, len: u64) -> SyscallResult {
    crate::kernel::security::check_permission(pid, Capability::INPUT_SERVER)?;
    let want = (len as usize).min(MAX_IO_SIZE);
    if want == 0 {
        return Ok(0);
    }
    let bytes = crate::drivers::keyboard::stdin_drain(want);
    if bytes.is_empty() {
        return Ok(0);
    }
    copy_to_user(pid, buf, &bytes)?;
    Ok(bytes.len() as i64)
}

/// Drain up to `max` keyboard events (`mikro_abi::KeyEvent`, 16 bytes each)
/// into `buf`; returns the count. The first call switches the GUI keyboard
/// path to events (see `drivers::keyboard::enable_event_mode`).
pub(super) fn sys_kbd_events(pid: ProcessId, buf: u64, max: u64) -> SyscallResult {
    crate::kernel::security::check_permission(pid, Capability::INPUT_SERVER)?;
    crate::drivers::keyboard::enable_event_mode();
    const EV: usize = core::mem::size_of::<mikro_abi::KeyEvent>();
    let want = (max as usize).min(MAX_IO_SIZE / EV);
    if want == 0 {
        return Ok(0);
    }
    let evs = crate::drivers::keyboard::drain_key_events(want);
    if evs.is_empty() {
        return Ok(0);
    }
    let bytes = unsafe { core::slice::from_raw_parts(evs.as_ptr() as *const u8, evs.len() * EV) };
    copy_to_user(pid, buf, bytes)?;
    Ok(evs.len() as i64)
}

/// Select the keyboard layout (`mikro_abi::KBD_LAYOUT_*`).
pub(super) fn sys_kbd_set_layout(pid: ProcessId, id: u64) -> SyscallResult {
    crate::kernel::security::check_permission(pid, Capability::INPUT_SERVER)?;
    if id > u8::MAX as u64 || !crate::drivers::keyboard::set_layout(id as u8) {
        return Err(SyscallError::EINVAL);
    }
    Ok(0)
}

/// The active keyboard layout id.
pub(super) fn sys_kbd_get_layout(_pid: ProcessId) -> SyscallResult {
    Ok(crate::drivers::keyboard::layout() as i64)
}

/// Gate for the kernel-shell bridge. Builtins judge the caller by the *global*
/// login session (`require_root`, `passwd`, `useradd`, ...), not by the calling
/// process, so the bridge is only sound while that session is the caller's own:
/// an interactive login must be active and the caller must run as that user.
/// Without this, a process left running across a logout (orphans are reparented
/// to init, so `sys_logout` does not reap them) could start a terminal while the
/// unauthenticated boot-time root session is in place and run `useradd` or
/// `passwd root` as root, or act as another user inside their session.
fn shell_bridge_gate(pid: ProcessId) -> Result<(), SyscallError> {
    crate::kernel::security::check_permission(pid, Capability::SHELL_BRIDGE)?;
    let Some((session_uid, _, _)) = crate::kernel::users::authenticated_identity() else {
        return Err(SyscallError::EPERM);
    };
    if super::process_uid(pid) != session_uid {
        crate::serial_println!("[shell-bridge] deny pid={}: not the session user", pid);
        return Err(SyscallError::EPERM);
    }
    Ok(())
}

/// Run a real shell command line and return its console output to the caller.
/// The kernel captures everything the command prints (via the VGA writer capture
/// hook), so the GUI terminal shows genuine OS command output (ls, cat, …).
pub(super) fn sys_shell_exec(pid: ProcessId, cmd_ptr: u64, cmd_len: u64, out_ptr: u64, out_len: u64) -> SyscallResult {
    shell_bridge_gate(pid)?;
    let cmdline = copy_string_from_user_len(pid, cmd_ptr, cmd_len, 1024)?;
    let trimmed = cmdline.trim();
    if trimmed.is_empty() {
        return Ok(0);
    }
    let parts: Vec<&str> = trimmed.split_whitespace().collect();
    let command = parts[0];
    let args: Vec<&str> = parts[1..].to_vec();

    crate::drivers::vga::capture_begin();
    crate::shell::commands::execute(command, &args);
    let out = crate::drivers::vga::capture_take().unwrap_or_default();

    let bytes = out.as_bytes();
    let n = bytes.len().min(out_len as usize);
    if n > 0 {
        copy_to_user(pid, out_ptr, &bytes[..n])?;
    }
    Ok(n as i64)
}

/// sys_shell_interactive() -> 1 if the global kernel shell is awaiting interactive
/// line input (a password sub-flow), else 0.
///
/// A GUI terminal calls this right after `sys_shell_exec` runs a builtin: if the
/// builtin entered `password_mode` (e.g. `passwd`/`su`/`login` printed a prompt
/// and is now collecting masked input), the terminal switches into forward mode
/// and routes subsequent keystrokes through `sys_shell_key` until this returns 0.
pub(super) fn sys_shell_interactive(pid: ProcessId) -> SyscallResult {
    shell_bridge_gate(pid)?;
    let interactive = crate::shell::SHELL.lock().password_mode;
    Ok(if interactive { 1 } else { 0 })
}

/// sys_shell_key(byte, out_ptr, out_len) -> captured-output length.
///
/// Drives the global kernel shell's interactive input handler with a single byte,
/// capturing everything it prints (the masked `*`, a `\x08 \x08` erase, the result
/// line, and the reprinted prompt) so the GUI terminal can render it. Only acts
/// while the shell is in `password_mode` — this keeps the path strictly for
/// interactive sub-flows and never triggers the normal command-execution path
/// (which would block the compositor); other bytes are ignored.
pub(super) fn sys_shell_key(pid: ProcessId, byte: u64, out_ptr: u64, out_len: u64) -> SyscallResult {
    shell_bridge_gate(pid)?;
    if !crate::shell::SHELL.lock().password_mode {
        return Ok(0);
    }
    let c = (byte as u8) as char;
    crate::drivers::vga::capture_begin();
    crate::shell::handle_key(c);
    let out = crate::drivers::vga::capture_take().unwrap_or_default();
    let bytes = out.as_bytes();
    let n = bytes.len().min(out_len as usize);
    if n > 0 {
        copy_to_user(pid, out_ptr, &bytes[..n])?;
    }
    Ok(n as i64)
}

/// Resolve a program name from a `sys_term_spawn` command line to an existing
/// executable path: tries it as given (relative to the caller's cwd) and then
/// under `/System/bin`. Returns the path only if the file exists and is an ELF image.
pub(super) fn resolve_program(pid: ProcessId, prog: &str) -> Option<String> {
    let mut candidates: Vec<String> = Vec::new();
    candidates.push(resolve_path(pid, prog));
    if !prog.starts_with('/') {
        candidates.push(format!("/System/bin/{}", prog));
    }
    for path in candidates {
        // Sandbox-check before touching the file, so a sandboxed process cannot
        // probe whether executables exist outside its namespace.
        if sandbox_check(pid, &path, false).is_err() {
            continue;
        }
        let data = {
            let fs = FILESYSTEM.lock();
            fs.read_file(&path).ok().map(|d| d.to_vec())
        };
        if let Some(data) = data {
            if crate::kernel::elf::is_elf(&data) {
                return Some(path);
            }
        }
    }
    None
}

/// sys_term_spawn(cmd_ptr, cmd_len) -> child pid (or -errno).
///
/// Parses a shell-style command line and launches the program as a real,
/// scheduler-managed Ring-3 process whose stdout/stderr is captured for a GUI
/// terminal. Understands the `run3`/`run`/`exec` launcher prefixes (and the
/// `--ring3` flag) so the terminal can pass a line through verbatim. Returns
/// `ENOEXEC` if the command does not resolve to an ELF program — the terminal
/// uses that as the signal to fall back to the synchronous builtin shell.
pub(super) fn sys_term_spawn(pid: ProcessId, cmd_ptr: u64, cmd_len: u64) -> SyscallResult {
    let cmdline = copy_string_from_user_len(pid, cmd_ptr, cmd_len, 1024)?;
    let mut parts: Vec<&str> = cmdline.split_whitespace().collect();
    if parts.is_empty() {
        return Err(SyscallError::EINVAL);
    }
    // Strip a launcher prefix (`run3 foo`, `exec foo`, `run foo`).
    if matches!(parts[0], "run3" | "run" | "exec") {
        parts.remove(0);
    }
    if parts.is_empty() {
        return Err(SyscallError::EINVAL);
    }
    let prog = parts[0];
    // Program args = everything after the program, minus the ring-toggle flag.
    let argv_rest: Vec<String> = parts[1..]
        .iter()
        .filter(|a| **a != "--ring3")
        .map(|a| String::from(*a))
        .collect();

    term_launch(pid, prog, argv_rest, [None, None, None])
}

/// Largest argv buffer `sys_term_spawn_ex` accepts.
const TERM_SPAWN_EX_ARGV_MAX: usize = 4096;

/// sys_term_spawn_ex(argv_ptr, argv_len, stdio_ptr) -> child pid (or -errno).
///
/// Like `term_spawn`, but takes a pre-split argv (NUL-separated, `argv[0]` is
/// the program) and an optional `[i32; 3]` at `stdio_ptr` naming fds in the
/// *caller's* table to install as the child's stdin/stdout/stderr (-1 = the
/// default: terminal-forwarded stdin / captured output). This is what lets the
/// terminal build pipelines (`a | b`) and redirections (`> file`, `< file`,
/// `2>&1`). Sockets can't be passed. Returns `ENOEXEC` for a non-ELF program.
pub(super) fn sys_term_spawn_ex(pid: ProcessId, argv_ptr: u64, argv_len: u64, stdio_ptr: u64) -> SyscallResult {
    if argv_len as usize > TERM_SPAWN_EX_ARGV_MAX {
        return Err(SyscallError::E2BIG);
    }
    let raw = copy_from_user(pid, argv_ptr, argv_len as usize, TERM_SPAWN_EX_ARGV_MAX)?;
    let mut args: Vec<String> = Vec::new();
    for part in raw.split(|b| *b == 0) {
        if part.is_empty() {
            continue;
        }
        let s = core::str::from_utf8(part).map_err(|_| SyscallError::EINVAL)?;
        args.push(String::from(s));
    }
    if args.is_empty() {
        return Err(SyscallError::EINVAL);
    }
    let prog = args.remove(0);

    let mut stdio: [Option<super::fd::FileDescriptor>; 3] = [None, None, None];
    if stdio_ptr != 0 {
        let raw = copy_from_user(pid, stdio_ptr, 12, 12)?;
        if raw.len() != 12 {
            return Err(SyscallError::EFAULT);
        }
        let tables = super::fd::FD_TABLES.lock();
        for (i, slot) in stdio.iter_mut().enumerate() {
            let fd = i32::from_le_bytes([raw[i * 4], raw[i * 4 + 1], raw[i * 4 + 2], raw[i * 4 + 3]]);
            if fd < 0 {
                continue;
            }
            let table = tables.get(&pid).ok_or(SyscallError::EBADF)?;
            let desc = table.get(fd)?;
            if desc.socket_id().is_some() {
                return Err(SyscallError::EINVAL);
            }
            *slot = Some(desc.clone());
        }
    }

    term_launch(pid, &prog, args, stdio)
}

/// Shared body of `term_spawn`/`term_spawn_ex`: resolve, check, create the child,
/// seed its stdio from `stdio` (None = default capture), register the job.
fn term_launch(
    pid: ProcessId,
    prog: &str,
    argv_rest: Vec<String>,
    stdio: [Option<super::fd::FileDescriptor>; 3],
) -> SyscallResult {
    let Some(path) = resolve_program(pid, prog) else {
        return Err(SyscallError::ENOEXEC);
    };

    crate::kernel::security::check_permission(pid, Capability::FS_EXEC)?;
    crate::kernel::security::check_permission(pid, Capability::PROC_CREATE)?;
    sandbox_check(pid, &path, false)?;
    crate::kernel::executor::check_exec_permission_for(pid, &path).map_err(|_| SyscallError::EACCES)?;
    if super::terminal::term_job_count(pid) >= super::terminal::MAX_TERM_JOBS_PER_OWNER {
        return Err(SyscallError::EAGAIN);
    }

    let data = {
        let fs = FILESYSTEM.lock();
        fs.read_file(&path).map_err(fs_error_to_syscall)?.to_vec()
    };
    if !crate::kernel::elf::is_elf(&data) {
        return Err(SyscallError::ENOEXEC);
    }

    // The child gets the terminal's environment (HOME/PATH/USER/PWD/LANG… as set
    // by the terminal via env_set) on its initial stack and in its env block.
    match crate::kernel::elf::create_process_env(&path, &data, argv_rest, &super::env_entries_of(pid)) {
        Ok(child) => {
            // Seed the child's redirected stdio before it can be dispatched.
            if stdio.iter().any(|s| s.is_some()) {
                let mut tables = super::fd::FD_TABLES.lock();
                let table = tables.entry(child).or_insert_with(super::fd::ProcessFdTable::new);
                for (i, desc) in stdio.into_iter().enumerate() {
                    if let Some(desc) = desc {
                        let _ = table.install(i as i32, desc);
                    }
                }
            }
            // The child runs as the terminal that launched it (same rule as
            // spawn/exec), not as the global login session — so e.g. an active
            // `sudo` elsewhere can't make terminal children root.
            crate::kernel::security::SECURITY.write().register_inherited(pid, child, &path);
            inherit_process_cwd(pid, child);
            super::env_inherit(pid, child);
            term_register(pid, child); // `pid` (the spawning terminal) owns the job
            crate::serial_println!("[syscall] term_spawn: pid={} launched {} as pid={}", pid, path, child);
            crate::kernel::usermode::request_dispatch();
            Ok(child as i64)
        }
        Err(_) => Err(SyscallError::ENOEXEC),
    }
}

/// sys_term_poll(child, out_ptr, out_len, status_ptr) -> bytes copied.
///
/// Drains up to `out_len` bytes of the captured child's pending console output
/// into `out_ptr`, and (if `status_ptr` is non-zero) writes a `SysTermStatus`
/// with the child's run state + exit code. Once the child has exited and its
/// buffer is fully drained, the job is removed.
pub(super) fn sys_term_poll(pid: ProcessId, child: u64, out_ptr: u64, out_len: u64, status_ptr: u64) -> SyscallResult {
    let child = child as ProcessId;

    // `pid` (the caller) must own the job — prevents cross-terminal output theft.
    let (bytes, alive, exit_code, dropped) = term_poll(pid, child, out_len as usize)?;

    if !bytes.is_empty() {
        copy_to_user(pid, out_ptr, &bytes)?;
    }
    if status_ptr != 0 {
        let status = SysTermStatus { alive: alive as u32, exit_code, dropped };
        copy_object_to_user(pid, status_ptr, &status)?;
    }
    Ok(bytes.len() as i64)
}

/// sys_term_input(child, buf, len) -> bytes accepted.
///
/// Forward keyboard input from the GUI terminal into a captured child's stdin
/// buffer; the child receives it on `read(fd 0)`. Lets interactive TUIs (e.g.
/// `edit`) take input even though the compositor owns the physical keyboard.
pub(super) fn sys_term_input(pid: ProcessId, child: u64, buf_ptr: u64, len: u64) -> SyscallResult {
    let data = copy_from_user(pid, buf_ptr, len as usize, TERM_IN_CAP)?;
    if data.is_empty() {
        return Ok(0);
    }
    // `pid` (the caller) must own the job; returns the bytes actually accepted.
    let accepted = term_push_input(pid, child as ProcessId, &data)?;
    Ok(accepted as i64)
}

// ── Guest session (284/285) ───────────────────────────────────────────────────

/// Delete the guest's temporary home (RAM tree + its on-disk mirror) and, if
/// `recreate`, make a fresh empty one owned by the guest (mode 0700).
fn guest_reset_home(recreate: bool) -> Result<(), SyscallError> {
    use crate::kernel::users::{GUEST_HOME, GUEST_UID};
    {
        let mut fs = FILESYSTEM.lock();
        if fs.exists(GUEST_HOME) {
            if let Err(e) = fs.delete_recursive(GUEST_HOME) {
                crate::serial_println!("[auth] guest home: delete failed: {:?}", e);
                return Err(fs_error_to_syscall(e));
            }
        }
    }
    // The on-disk mirror is best-effort (a disk without the boot-fs volume
    // has nothing to remove or sync); the RAM tree is what the session uses.
    if let Err(e) = super::persist::remove_tree_from_disk(GUEST_HOME) {
        crate::serial_println!("[auth] guest home: on-disk removal failed: {:?}", e);
    }
    if !recreate {
        return Ok(());
    }
    {
        let mut fs = FILESYSTEM.lock();
        if let Err(e) = fs.create_dir_all(GUEST_HOME) {
            crate::serial_println!("[auth] guest home: create failed: {:?}", e);
            return Err(fs_error_to_syscall(e));
        }
        for sub in ["Desktop", "Documents", "Pictures"] {
            let _ = fs.create_dir(GUEST_HOME, sub);
            let p = format!("{}/{}", GUEST_HOME, sub);
            let _ = fs.set_owner(&p, GUEST_UID, GUEST_UID);
            let _ = fs.set_mode(&p, 0o700);
        }
        let _ = fs.set_owner(GUEST_HOME, GUEST_UID, GUEST_UID);
        let _ = fs.set_mode(GUEST_HOME, 0o700);
    }
    if let Err(e) = super::persist::sync_tree_to_disk(GUEST_HOME) {
        crate::serial_println!("[auth] guest home: on-disk sync failed: {:?}", e);
    }
    Ok(())
}

/// `guest_login()` — open the passwordless, temporary guest session (see
/// `users::GUEST_UID`). `LOGIN_AGENT`-gated (the greeter). Re-entering it while
/// the guest session is active (the screen was locked) just resumes it; while
/// another user's session is authenticated it is refused, like `sys_login`.
pub(super) fn sys_guest_login(pid: ProcessId) -> SyscallResult {
    use crate::kernel::users::{GUEST_UID, USER_MANAGER};
    crate::kernel::security::check_permission(pid, Capability::LOGIN_AGENT)?;
    {
        let mgr = USER_MANAGER.lock();
        if mgr.authenticated_username().is_some() {
            return if mgr.is_guest_session() { Ok(GUEST_UID as i64) } else { Err(SyscallError::EPERM) };
        }
    }
    if let Err(e) = guest_reset_home(true) {
        crate::serial_println!("[auth] guest login refused: home setup failed ({:?})", e);
        return Err(e);
    }
    USER_MANAGER.lock().login_guest();
    crate::serial_println!("[auth] guest session opened via pid={} (home {})", pid, crate::kernel::users::GUEST_HOME);
    Ok(GUEST_UID as i64)
}

/// `guest_wipe()` — delete the guest's temporary home after its session ended.
/// `LOGIN_AGENT`/`DISPLAY_SERVER`-gated; refused while the guest is logged in.
pub(super) fn sys_guest_wipe(pid: ProcessId) -> SyscallResult {
    use crate::kernel::security::has_capability;
    if !has_capability(pid, Capability::LOGIN_AGENT) && !has_capability(pid, Capability::DISPLAY_SERVER) {
        return Err(SyscallError::EPERM);
    }
    if crate::kernel::users::USER_MANAGER.lock().is_guest_session() {
        return Err(SyscallError::EBUSY);
    }
    guest_reset_home(false)?;
    crate::serial_println!("[auth] guest home wiped via pid={}", pid);
    Ok(0)
}
