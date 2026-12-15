//! User-account management syscalls (320–324): create / delete accounts,
//! per-user avatars, and the detailed account listing for a Users settings
//! page.
//!
//! ## Who counts as an administrator
//! A caller is an admin when it is
//!  * a root process (`privileged` / euid 0), or
//!  * a process whose effective uid is an account with the Admin or Root role
//!    (e.g. an app launched in an Admin's session, or a console login), or
//!  * the display server (`DISPLAY_SERVER`: the compositor, which hosts the
//!    in-process Settings window) while the authenticated session's role is
//!    Admin or Root — it acts on behalf of the logged-in user.
//! The compositor otherwise runs as the unprivileged service uid, so with no
//! (or a non-admin) session it gets nothing.
//!
//! ## Storage
//! Accounts live in `/etc/shadow` (salted PBKDF2 hashes; see `kernel::users`).
//! Avatars are kernel-managed files `/etc/avatars/<uid>.png` (root:root 0644,
//! dir 0755) mirrored to the on-disk MikroFS; they are re-validated on every
//! read, so a file tampered with on disk is never handed to the greeter.

use alloc::format;
use alloc::string::String;
use alloc::vec::Vec;

use crate::kernel::scheduler::ProcessId;
use crate::kernel::security::{has_capability, Capability, SECURITY};
use crate::kernel::users::{self, rules, AccountError, Privilege, UserId, USER_MANAGER};
use crate::servers::filesystem::FILESYSTEM;

use super::abi::{SyscallError, SyscallResult};
use super::copy::*;
use super::fill_fixed;

use mikro_abi::{
    USER_CREATE_ADMIN, USER_FLAG_CURRENT, USER_FLAG_HAS_AVATAR, USER_FLAG_HAS_PASSWORD, USER_FLAG_LOCKED,
    USER_FLAG_SYSTEM, USER_REC_LEN,
};

const AVATAR_DIR: &str = "/etc/avatars";

fn avatar_path(uid: UserId) -> String {
    format!("{}/{}.png", AVATAR_DIR, uid)
}

/// Who is calling, for the account syscalls: `(acting uid, is_admin)`, or
/// `None` if the caller acts for nobody (no context; the display server with
/// no authenticated session).
fn caller_identity(pid: ProcessId) -> Option<(UserId, bool)> {
    if has_capability(pid, Capability::DISPLAY_SERVER) {
        let (uid, _, role) = users::authenticated_identity()?;
        return Some((uid, role >= Privilege::Admin));
    }
    let (euid, privileged) = {
        let sec = SECURITY.read();
        let ctx = sec.get_context(pid)?;
        (ctx.euid, ctx.privileged)
    };
    if privileged || euid == 0 {
        return Some((0, true));
    }
    let admin = USER_MANAGER
        .lock()
        .get_user_by_uid(euid)
        .map_or(false, |u| !u.locked && u.privilege >= Privilege::Admin);
    Some((euid, admin))
}

fn require_admin(pid: ProcessId, what: &str) -> Result<UserId, SyscallError> {
    match caller_identity(pid) {
        Some((uid, true)) => Ok(uid),
        other => {
            crate::serial_println!(
                "[accounts] pid={} (uid={:?}) denied {}: not an administrator",
                pid, other.map(|o| o.0), what
            );
            audit(pid, other.map_or(u32::MAX, |o| o.0), false, format!("{} denied: not an administrator", what));
            Err(SyscallError::EPERM)
        }
    }
}

fn audit(pid: ProcessId, uid: UserId, success: bool, details: String) {
    use crate::kernel::security::AuditEventType;
    let kind = if success { AuditEventType::CapabilityUse } else { AuditEventType::PermissionDenied };
    SECURITY.write().record_event(pid, uid, kind, success, details);
}

/// Copy a login name in from user space: length-checked BEFORE copying (no
/// silent truncation) and restricted to the account-name alphabet.
fn copy_name(pid: ProcessId, ptr: u64, len: u64) -> Result<String, SyscallError> {
    if len == 0 || len > rules::MAX_USERNAME_LEN as u64 {
        return Err(SyscallError::EINVAL);
    }
    let bytes = copy_from_user(pid, ptr, len as usize, rules::MAX_USERNAME_LEN)?;
    if !rules::lookup_name_ok(&bytes) {
        return Err(SyscallError::EINVAL);
    }
    // lookup_name_ok admits only ASCII, so this cannot fail.
    String::from_utf8(bytes).map_err(|_| SyscallError::EINVAL)
}

fn uid_of(name: &str) -> Option<UserId> {
    USER_MANAGER.lock().get_user_by_name(name).map(|u| u.uid)
}

// ── Home folders ──────────────────────────────────────────────────────────────

/// Create `/Users/<name>` (+ Desktop, Documents, Pictures) owned by the new
/// user, mode 0755 like the stock `/Users/user`. `/Users` is normally served by
/// the Ring-3 fsd (after the boot pivot), where the dirs are queued as
/// kernel-originated mkdirs; otherwise they go into the resident VFS and are
/// mirrored to disk. An existing folder (an earlier account of the same name)
/// is reused and handed to the new owner.
fn provision_home(home: &str, uid: UserId, gid: u32) {
    const MODE: u32 = 0o755;
    let subs = ["Desktop", "Documents", "Pictures"];
    if super::fs::fsd_serves(home) {
        super::fsd::seed_mkdir_owned(home, uid, gid, MODE);
        super::fsd::seed_setowner(home, uid, gid, MODE as u16, 0);
        for sub in subs {
            let p = format!("{}/{}", home, sub);
            super::fsd::seed_mkdir_owned(&p, uid, gid, MODE);
            super::fsd::seed_setowner(&p, uid, gid, MODE as u16, 0);
        }
        return;
    }
    {
        let mut fs = FILESYSTEM.lock();
        if let Err(e) = fs.create_dir_all(home) {
            crate::serial_println!("[accounts] home {}: create failed: {:?}", home, e);
            return;
        }
        let _ = fs.set_owner(home, uid, gid);
        let _ = fs.set_mode(home, MODE as u16);
        for sub in subs {
            let p = format!("{}/{}", home, sub);
            let _ = fs.create_dir_all(&p);
            let _ = fs.set_owner(&p, uid, gid);
            let _ = fs.set_mode(&p, MODE as u16);
        }
    }
    if let Err(e) = super::persist::sync_tree_to_disk(home) {
        crate::serial_println!("[accounts] home {}: on-disk sync failed: {:?}", home, e);
    }
}

// ── Avatars ───────────────────────────────────────────────────────────────────

/// The stored avatar of `uid`, if present and still a sane PNG.
fn load_avatar(uid: UserId) -> Option<Vec<u8>> {
    let path = avatar_path(uid);
    let data = FILESYSTEM.lock().read_file(&path).ok().map(|b| b.to_vec())?;
    rules::check_png(&data).ok()?;
    Some(data)
}

fn has_avatar(uid: UserId) -> bool {
    let path = avatar_path(uid);
    FILESYSTEM.lock().exists(&path)
}

fn store_avatar(uid: UserId, png: &[u8]) -> Result<(), SyscallError> {
    let path = avatar_path(uid);
    {
        let mut fs = FILESYSTEM.lock();
        fs.create_dir_all(AVATAR_DIR).map_err(super::fs_error_to_syscall)?;
        let _ = fs.set_owner(AVATAR_DIR, 0, 0);
        let _ = fs.set_mode(AVATAR_DIR, 0o755);
        fs.write_file(&path, png).map_err(super::fs_error_to_syscall)?;
        let _ = fs.set_owner(&path, 0, 0);
        let _ = fs.set_mode(&path, 0o644);
    }
    super::persist::sync_content_to_disk(&path, png)
}

fn remove_avatar(uid: UserId) {
    let path = avatar_path(uid);
    let existed = {
        let mut fs = FILESYSTEM.lock();
        fs.exists(&path) && fs.delete(&path).is_ok()
    };
    if existed {
        if let Err(e) = super::persist::remove_from_disk(&path) {
            crate::serial_println!("[accounts] avatar {}: on-disk removal failed: {:?}", path, e);
        }
    }
}

// ── Syscalls ──────────────────────────────────────────────────────────────────

/// `user_create(name, name_len, pass, pass_len, flags)` — see `SYS_USER_CREATE`.
pub(super) fn sys_user_create(
    pid: ProcessId,
    name_ptr: u64,
    name_len: u64,
    pass_ptr: u64,
    pass_len: u64,
    flags: u64,
) -> SyscallResult {
    let caller = require_admin(pid, "user_create")?;
    if flags & !USER_CREATE_ADMIN != 0 {
        return Err(SyscallError::EINVAL);
    }
    let name = copy_name(pid, name_ptr, name_len)?;
    if pass_len == 0 || pass_len > rules::MAX_PASSWORD_BYTES as u64 {
        return Err(SyscallError::EINVAL);
    }
    let password = copy_string_from_user_len(pid, pass_ptr, pass_len, rules::MAX_PASSWORD_BYTES)?;
    let role = if flags & USER_CREATE_ADMIN != 0 { Privilege::Admin } else { Privilege::User };

    let res = USER_MANAGER.lock().create_account(&name, &password, role);
    drop(password);
    let (uid, gid, home) = match res {
        Ok(v) => v,
        Err(e) => {
            crate::serial_println!("[accounts] create {:?} by uid={} refused: {:?}", name, caller, e);
            return Err(match e {
                AccountError::InvalidName | AccountError::InvalidPassword => SyscallError::EINVAL,
                AccountError::Exists => SyscallError::EEXIST,
                AccountError::TableFull => SyscallError::EDQUOT,
                AccountError::NotFound => SyscallError::ENOENT,
                AccountError::Protected | AccountError::InUse => SyscallError::EPERM,
            });
        }
    };
    users::save_to_disk();
    // A stale avatar file from a long-gone account must not show up.
    remove_avatar(uid);
    provision_home(&home, uid, gid);
    crate::serial_println!(
        "[accounts] created {:?} uid={} role={} by uid={} (pid={})",
        name, uid, role.as_str(), caller, pid
    );
    audit(pid, caller, true, format!("user_create {} uid={} role={}", name, uid, role.as_str()));
    Ok(0)
}

/// `user_delete(name, name_len)` — see `SYS_USER_DELETE`.
pub(super) fn sys_user_delete(pid: ProcessId, name_ptr: u64, name_len: u64) -> SyscallResult {
    let caller = require_admin(pid, "user_delete")?;
    let name = copy_name(pid, name_ptr, name_len)?;
    let res = USER_MANAGER.lock().delete_account(&name);
    let uid = match res {
        Ok(uid) => uid,
        Err(e) => {
            crate::serial_println!("[accounts] delete {:?} by uid={} refused: {:?}", name, caller, e);
            audit(pid, caller, false, format!("user_delete {} refused: {:?}", name, e));
            return Err(match e {
                AccountError::NotFound => SyscallError::ENOENT,
                AccountError::InUse => SyscallError::EBUSY,
                _ => SyscallError::EPERM,
            });
        }
    };
    users::save_to_disk();
    remove_avatar(uid);
    crate::serial_println!(
        "[accounts] deleted {:?} uid={} by uid={} (pid={}); home folder kept",
        name, uid, caller, pid
    );
    audit(pid, caller, true, format!("user_delete {} uid={}", name, uid));
    Ok(0)
}

/// `user_set_avatar(name, name_len, png, png_len)` — see `SYS_USER_SET_AVATAR`.
pub(super) fn sys_user_set_avatar(
    pid: ProcessId,
    name_ptr: u64,
    name_len: u64,
    png_ptr: u64,
    png_len: u64,
) -> SyscallResult {
    let (caller, admin) = caller_identity(pid).ok_or(SyscallError::EPERM)?;
    let name = copy_name(pid, name_ptr, name_len)?;
    let uid = uid_of(&name).ok_or(SyscallError::ENOENT)?;
    if uid != caller && !admin {
        audit(pid, caller, false, format!("user_set_avatar {} denied", name));
        return Err(SyscallError::EPERM);
    }
    if png_len == 0 {
        remove_avatar(uid);
        crate::serial_println!("[accounts] avatar of {:?} cleared by uid={}", name, caller);
        return Ok(0);
    }
    if png_len > rules::AVATAR_MAX_BYTES as u64 {
        return Err(SyscallError::E2BIG);
    }
    let png = copy_from_user(pid, png_ptr, png_len as usize, rules::AVATAR_MAX_BYTES)?;
    if let Err(e) = rules::check_png(&png) {
        crate::serial_println!("[accounts] avatar for {:?} rejected: {:?}", name, e);
        return Err(SyscallError::EINVAL);
    }
    // The account may have been deleted meanwhile; don't leave an orphan.
    if uid_of(&name) != Some(uid) {
        return Err(SyscallError::ENOENT);
    }
    store_avatar(uid, &png)?;
    crate::serial_println!("[accounts] avatar of {:?} set ({} bytes) by uid={}", name, png.len(), caller);
    Ok(0)
}

/// `user_get_avatar(name, name_len, buf, cap)` — see `SYS_USER_GET_AVATAR`.
pub(super) fn sys_user_get_avatar(pid: ProcessId, name_ptr: u64, name_len: u64, buf_ptr: u64, cap: u64) -> SyscallResult {
    let name = copy_name(pid, name_ptr, name_len)?;
    let uid = uid_of(&name).ok_or(SyscallError::ENOENT)?;
    let data = load_avatar(uid).ok_or(SyscallError::ENOENT)?;
    if cap as usize >= data.len() && cap != 0 {
        copy_to_user(pid, buf_ptr, &data)?;
    }
    Ok(data.len() as i64)
}

/// `user_list(out, max)` — see `SYS_USER_LIST`.
pub(super) fn sys_user_list(pid: ProcessId, out_ptr: u64, max_entries: u64) -> SyscallResult {
    let allowed = has_capability(pid, Capability::LOGIN_AGENT)
        || match caller_identity(pid) {
            Some((0, _)) => true,
            Some((uid, _)) => USER_MANAGER.lock().get_user_by_uid(uid).is_some(),
            None => false,
        };
    if !allowed {
        return Err(SyscallError::EPERM);
    }
    let max = (max_entries as usize).min(users::MAX_ACCOUNTS);
    if max == 0 {
        return Ok(0);
    }
    validate_user_range(pid, out_ptr, max * USER_REC_LEN, true)?;

    let session_uid = users::authenticated_identity().map(|(u, _, _)| u);
    // Snapshot under the lock, then probe avatar files without it (the VFS
    // lock must not nest inside USER_MANAGER).
    let rows: Vec<(UserId, u32, u8, u8, [u8; 32])> = {
        let mgr = USER_MANAGER.lock();
        mgr.list_users()
            .iter()
            .take(max)
            .map(|u| {
                let mut flags = 0u8;
                if u.locked { flags |= USER_FLAG_LOCKED; }
                if u.has_password() { flags |= USER_FLAG_HAS_PASSWORD; }
                if session_uid == Some(u.uid) { flags |= USER_FLAG_CURRENT; }
                if u.uid == 0 || u.privilege == Privilege::Root { flags |= USER_FLAG_SYSTEM; }
                let mut name = [0u8; 32];
                fill_fixed(&mut name, u.username.as_bytes());
                (u.uid, u.primary_gid, u.privilege as u8, flags, name)
            })
            .collect()
    };
    let mut bytes = Vec::with_capacity(rows.len() * USER_REC_LEN);
    for (uid, gid, role, mut flags, name) in rows {
        if has_avatar(uid) {
            flags |= USER_FLAG_HAS_AVATAR;
        }
        let start = bytes.len();
        bytes.extend_from_slice(&uid.to_le_bytes());
        bytes.extend_from_slice(&gid.to_le_bytes());
        bytes.push(role);
        bytes.push(flags);
        bytes.extend_from_slice(&[0, 0]);
        bytes.extend_from_slice(&name);
        bytes.resize(start + USER_REC_LEN, 0);
    }
    copy_to_user(pid, out_ptr, &bytes)?;
    Ok((bytes.len() / USER_REC_LEN) as i64)
}
