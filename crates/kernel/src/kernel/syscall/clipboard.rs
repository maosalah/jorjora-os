//! Global-clipboard syscalls: set/get the current clip and read history entries.
//! The clipboard is the logged-in user's data (copied passwords included), so
//! only processes running as that user, the display server and the login agent
//! may touch it; services, other users' processes and anything left over from
//! an earlier session get EPERM. All copies go through the validated
//! user-access helpers.

use crate::kernel::scheduler::ProcessId;
use super::abi::{SyscallError, SyscallResult};
use super::copy;
use crate::kernel::clipboard;
use crate::kernel::security::{has_capability, Capability};

/// The caller must be the session user's process, the display server or the
/// login agent.
fn clip_gate(pid: ProcessId) -> Result<(), SyscallError> {
    if has_capability(pid, Capability::DISPLAY_SERVER) || has_capability(pid, Capability::LOGIN_AGENT) {
        return Ok(());
    }
    match crate::kernel::users::authenticated_identity() {
        Some((uid, _, _)) if super::process_uid(pid) == uid => Ok(()),
        _ => Err(SyscallError::EPERM),
    }
}

/// SYS_CLIP_SET(ptr, len): replace the current clip with `len` bytes at `ptr`
/// (truncated to `MAX_CLIP`). Returns the number of bytes stored.
pub(super) fn sys_clip_set(pid: ProcessId, ptr: u64, len: u64) -> SyscallResult {
    clip_gate(pid)?;
    if len == 0 {
        clipboard::set(&[]);
        return Ok(0);
    }
    let bytes = copy::copy_from_user(pid, ptr, len as usize, clipboard::MAX_CLIP)?;
    clipboard::set(&bytes);
    Ok(bytes.len() as i64)
}

/// SYS_CLIP_GET(ptr, max): copy up to `max` bytes of the current clip to `ptr`.
/// Returns the clip's full length (so the caller can tell if it was truncated);
/// with ptr=0 or max=0, just returns the length (a size probe).
pub(super) fn sys_clip_get(pid: ProcessId, ptr: u64, max: u64) -> SyscallResult {
    clip_gate(pid)?;
    let clip = clipboard::get();
    let total = clip.len();
    if ptr != 0 && max != 0 && total != 0 {
        let n = total.min(max as usize);
        copy::copy_to_user(pid, ptr, &clip[..n])?;
    }
    Ok(total as i64)
}

/// SYS_CLIP_HIST(idx, ptr, max): with ptr=0, return the history entry count.
/// Otherwise copy up to `max` bytes of history entry `idx` (0 = most recent) to
/// `ptr` and return that entry's full length, or -1 if `idx` is out of range.
pub(super) fn sys_clip_hist(pid: ProcessId, idx: u64, ptr: u64, max: u64) -> SyscallResult {
    clip_gate(pid)?;
    if ptr == 0 {
        return Ok(clipboard::hist_count() as i64);
    }
    match clipboard::hist_get(idx as usize) {
        Some(entry) => {
            let total = entry.len();
            if max != 0 && total != 0 {
                let n = total.min(max as usize);
                copy::copy_to_user(pid, ptr, &entry[..n])?;
            }
            Ok(total as i64)
        }
        None => Ok(-1),
    }
}

// ── Image clips (typed clipboard) ────────────────────────────────────────────

/// SYS_CLIP_SET_IMAGE(ptr, len): make the PNG at `ptr` the current clip.
/// len 0 clears the clipboard. Returns `len`; EINVAL (not a PNG), E2BIG.
pub(super) fn sys_clip_set_image(pid: ProcessId, ptr: u64, len: u64) -> SyscallResult {
    clip_gate(pid)?;
    if len == 0 {
        clipboard::set(&[]);
        return Ok(0);
    }
    if len as usize > clipboard::MAX_IMAGE {
        return Err(SyscallError::E2BIG);
    }
    let bytes = copy::copy_from_user(pid, ptr, len as usize, clipboard::MAX_IMAGE)?;
    let n = bytes.len();
    match clipboard::set_image(bytes) {
        Ok(_) => Ok(n as i64),
        Err(clipboard::ImageError::TooBig) => Err(SyscallError::E2BIG),
        Err(clipboard::ImageError::NotPng) => Err(SyscallError::EINVAL),
    }
}

/// SYS_CLIP_GET_IMAGE(ptr, cap): copy the current image clip's PNG to `ptr`
/// if it fits in `cap`. Returns the PNG length (0 = the clip is not an image).
pub(super) fn sys_clip_get_image(pid: ProcessId, ptr: u64, cap: u64) -> SyscallResult {
    clip_gate(pid)?;
    let Some(png) = clipboard::image() else { return Ok(0) };
    if ptr != 0 && cap as usize >= png.len() {
        copy::copy_to_user(pid, ptr, &png)?;
    }
    Ok(png.len() as i64)
}

/// SYS_CLIP_INFO(out): the current clip's format; fills a `ClipInfo` at `out`
/// when non-zero.
pub(super) fn sys_clip_info(pid: ProcessId, out: u64) -> SyscallResult {
    clip_gate(pid)?;
    let (format, bytes, width, height, serial) = clipboard::info();
    if out != 0 {
        let info = mikro_abi::ClipInfo { format, width, height, _reserved: 0, bytes: bytes as u64, serial };
        copy::copy_object_to_user(pid, out, &info)?;
    }
    Ok(format as i64)
}
