//! USB camera syscalls (330-333): `camera_info`, `camera_start`,
//! `camera_frame`, `camera_stop`. The driver is `drivers::xhci` + the frame
//! store in `drivers::usb::uvc`.
//!
//! Access: only processes running as the logged-in session's user (no
//! session → nobody; system services and other users' processes are refused).
//! One client streams at a time; another session process can take over once
//! the current client has exited or stopped fetching frames (the driver also
//! stops a stream on its own ~5 s after the client goes quiet, so a client
//! that dies never leaves the camera running).

use crate::drivers::usb::uvc;
use crate::drivers::xhci;
use crate::kernel::scheduler::ProcessId;

use super::abi::{SyscallError, SyscallResult};
use super::copy::{copy_object_to_user, copy_to_user};

/// The caller must run as the authenticated session's user.
fn session_gate(pid: ProcessId) -> Result<(), SyscallError> {
    let Some((uid, _, _)) = crate::kernel::users::authenticated_identity() else {
        return Err(SyscallError::EACCES);
    };
    let caller = crate::kernel::security::SECURITY.read().get_context(pid).map(|c| c.uid).unwrap_or(u32::MAX);
    if caller == uid {
        Ok(())
    } else {
        Err(SyscallError::EACCES)
    }
}

fn process_alive(pid: u64) -> bool {
    let pm = crate::kernel::process::PROCESS_MANAGER.lock();
    pm.get_process(pid).map_or(false, |p| p.state != crate::kernel::process::ProcessState::Terminated)
}

fn now() -> u64 {
    crate::kernel::interrupts::get_ticks()
}

pub(super) fn sys_camera_info(pid: ProcessId, out_ptr: u64) -> SyscallResult {
    session_gate(pid)?;
    let info = xhci::camera_info();
    copy_object_to_user(pid, out_ptr, &info)?;
    Ok(info.present as i64)
}

pub(super) fn sys_camera_start(pid: ProcessId) -> SyscallResult {
    session_gate(pid)?;
    let owner = uvc::owner();
    if owner == pid && uvc::is_streaming() {
        uvc::touch(now());
        return Ok(0);
    }
    if owner != 0 && owner != pid {
        let quiet = now().saturating_sub(uvc::last_seen()) > uvc::CLIENT_TIMEOUT_TICKS;
        if process_alive(owner) && !quiet {
            return Err(SyscallError::EBUSY);
        }
        // The previous client is gone: take over.
        xhci::camera_stop();
    }
    // Claim before starting so the watchdog sees a fresh client.
    uvc::set_owner(pid, now());
    match xhci::camera_start() {
        Ok(()) => {
            uvc::set_owner(pid, now());
            uvc::set_delivered(0);
            Ok(0)
        }
        Err(e) => {
            uvc::clear_owner();
            Err(match e {
                xhci::CamError::NoDevice => SyscallError::ENXIO,
                xhci::CamError::NoMemory => SyscallError::ENOMEM,
                xhci::CamError::Device => SyscallError::EIO,
            })
        }
    }
}

pub(super) fn sys_camera_frame(pid: ProcessId, buf_ptr: u64, buf_len: u64, meta_ptr: u64) -> SyscallResult {
    session_gate(pid)?;
    if uvc::owner() != pid || !uvc::is_streaming() {
        return Err(SyscallError::ENOTCONN);
    }
    uvc::touch(now());
    let (len, seq, format, width, height, dropped) = uvc::peek();
    let mut meta = mikro_abi::CameraFrameMeta::zeroed();
    meta.dropped = dropped;
    if seq <= uvc::delivered() || len == 0 {
        if meta_ptr != 0 {
            copy_object_to_user(pid, meta_ptr, &meta)?;
        }
        return Ok(0);
    }
    if (buf_len as usize) < len {
        meta.format = format;
        meta.width = width;
        meta.height = height;
        meta.bytes = len as u32;
        meta.sequence = seq;
        if meta_ptr != 0 {
            copy_object_to_user(pid, meta_ptr, &meta)?;
        }
        return Err(SyscallError::EMSGSIZE);
    }
    let Some(t) = uvc::take_newer(uvc::delivered()) else {
        if meta_ptr != 0 {
            copy_object_to_user(pid, meta_ptr, &meta)?;
        }
        return Ok(0);
    };
    let n = t.len.min(t.buf.len());
    // The frame may have been replaced by a bigger one between peek and take.
    let r = if (buf_len as usize) < n { Err(SyscallError::EMSGSIZE) } else { copy_to_user(pid, buf_ptr, &t.buf[..n]) };
    meta = mikro_abi::CameraFrameMeta {
        format: t.format,
        width: t.width,
        height: t.height,
        bytes: n as u32,
        sequence: t.seq,
        timestamp_ms: t.timestamp_ms,
        dropped: t.dropped,
        _reserved: 0,
    };
    if r.is_ok() {
        uvc::set_delivered(t.seq);
    }
    uvc::give_back(t);
    r?;
    if meta_ptr != 0 {
        copy_object_to_user(pid, meta_ptr, &meta)?;
    }
    Ok(n as i64)
}

pub(super) fn sys_camera_stop(pid: ProcessId) -> SyscallResult {
    session_gate(pid)?;
    let owner = uvc::owner();
    if owner == pid || (owner == 0 && uvc::is_streaming()) {
        xhci::camera_stop();
    }
    Ok(0)
}
