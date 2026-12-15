//! MikroFS persistence policy: mirroring VFS mutations to the on-disk filesystem.
//!
//! The in-memory VFS is a write-through cache; the on-disk MikroFS is the source
//! of truth. After a filesystem syscall mutates a *persistent* path, `fs.rs` calls
//! the matching `*_to_disk` helper here to reflect the change on disk. Synthetic
//! trees (`/dev`, `/proc`, `/sys`, `/bin`) and the RAM-only `/tmp` are rebuilt
//! every boot and never persisted — `is_persistent_path` is the gate. (Per refactoring.md §12 this
//! policy will eventually move under `kernel/storage`; isolating it here is the
//! first step.)

use alloc::format;
use alloc::string::String;
use alloc::vec::Vec;

use crate::servers::filesystem::{FileType, FILESYSTEM};

use super::abi::SyscallError;
use super::fs_error_to_syscall;

pub(super) fn is_synthetic_path(path: &str) -> bool {
    // /System and /Applications are the read-only, kernel-resident boot-fs
    // (re-installed from the embedded image each boot), so they are NOT mirrored
    // to the on-disk MikroFS — like the synthetic /dev /proc /sys trees.
    // /tmp is RAM-only (tmpfs semantics): never persisted, and MikroFS purges
    // any `tmp/` entries an older kernel left on disk at boot (C-14).
    matches!(path, "/dev" | "/proc" | "/sys" | "/System" | "/Applications" | "/tmp")
        || path.starts_with("/dev/")
        || path.starts_with("/proc/")
        || path.starts_with("/sys/")
        || path.starts_with("/System/")
        || path.starts_with("/Applications/")
        || path.starts_with("/tmp/")
}

/// Every real path under `/` is backed by disk; the in-memory VFS is a
/// write-through cache and the on-disk MikroFS is the source of truth.
pub(super) fn is_persistent_path(path: &str) -> bool {
    path.len() > 1 && path.starts_with('/') && !is_synthetic_path(path)
}

/// Map a VFS path to its on-disk MikroFS name (paths are stored without the
/// leading `/`, e.g. `/home/user/x` -> `home/user/x`).
pub(super) fn disk_name_for_path(path: &str) -> Option<String> {
    if is_persistent_path(path) {
        Some(String::from(&path[1..]))
    } else {
        None
    }
}

pub(super) fn sync_content_to_disk(path: &str, content: &[u8]) -> Result<(), SyscallError> {
    let Some(disk_name) = disk_name_for_path(path) else {
        return Ok(());
    };
    sync_parent_dirs_to_disk(path)?;

    let attrs = {
        let fs = FILESYSTEM.lock();
        fs.stat(path)
            .map(|info| info.to_disk_attrs())
            .map_err(fs_error_to_syscall)?
    };

    if !crate::servers::mikrofs::exists(&disk_name) {
        crate::servers::mikrofs::create_file(&disk_name).map_err(|_| SyscallError::EIO)?;
    } else if crate::servers::mikrofs::is_dir(&disk_name).unwrap_or(false) {
        crate::servers::mikrofs::delete_file(&disk_name).map_err(|_| SyscallError::EIO)?;
        crate::servers::mikrofs::create_file(&disk_name).map_err(|_| SyscallError::EIO)?;
    }
    crate::servers::mikrofs::write_file(&disk_name, content).map_err(|_| SyscallError::EIO)?;
    crate::servers::mikrofs::set_attributes(&disk_name, &attrs).map_err(|_| SyscallError::EIO)?;
    Ok(())
}

pub(super) fn sync_dir_to_disk(path: &str) -> Result<(), SyscallError> {
    let Some(disk_name) = disk_name_for_path(path) else {
        return Ok(());
    };

    let attrs = {
        let fs = FILESYSTEM.lock();
        let info = fs.stat(path).map_err(fs_error_to_syscall)?;
        if info.file_type != FileType::Directory && info.file_type != FileType::MountPoint {
            return Err(SyscallError::ENOTDIR);
        }
        info.to_disk_attrs()
    };

    if !crate::servers::mikrofs::exists(&disk_name) {
        crate::servers::mikrofs::create_dir(&disk_name).map_err(|_| SyscallError::EIO)?;
    } else if !crate::servers::mikrofs::is_dir(&disk_name).unwrap_or(false) {
        crate::servers::mikrofs::delete_file(&disk_name).map_err(|_| SyscallError::EIO)?;
        crate::servers::mikrofs::create_dir(&disk_name).map_err(|_| SyscallError::EIO)?;
    }
    crate::servers::mikrofs::set_attributes(&disk_name, &attrs).map_err(|_| SyscallError::EIO)?;
    Ok(())
}

pub(super) fn sync_parent_dirs_to_disk(path: &str) -> Result<(), SyscallError> {
    let Some(disk_name) = disk_name_for_path(path) else {
        return Ok(());
    };
    let parts: Vec<&str> = disk_name.split('/').filter(|p| !p.is_empty()).collect();
    let mut current = String::new();
    for part in parts.iter().take(parts.len().saturating_sub(1)) {
        current.push('/');
        current.push_str(part);
        sync_dir_to_disk(&current)?;
    }
    Ok(())
}

pub(super) fn sync_attrs_to_disk(path: &str) -> Result<(), SyscallError> {
    let Some(disk_name) = disk_name_for_path(path) else {
        return Ok(());
    };
    if !crate::servers::mikrofs::exists(&disk_name) {
        return Ok(());
    }

    let attrs = {
        let fs = FILESYSTEM.lock();
        fs.stat(path)
            .map(|info| info.to_disk_attrs())
            .map_err(fs_error_to_syscall)?
    };
    crate::servers::mikrofs::set_attributes(&disk_name, &attrs).map_err(|_| SyscallError::EIO)
}

pub(super) fn remove_from_disk(path: &str) -> Result<(), SyscallError> {
    if let Some(disk_name) = disk_name_for_path(path) {
        if crate::servers::mikrofs::exists(&disk_name) {
            crate::servers::mikrofs::delete_file(&disk_name).map_err(|_| SyscallError::EIO)?;
        }
    }
    Ok(())
}

pub(super) fn remove_tree_from_disk(path: &str) -> Result<(), SyscallError> {
    let Some(disk_name) = disk_name_for_path(path) else {
        return Ok(());
    };

    let mut prefix = disk_name.clone();
    prefix.push('/');
    let mut names: Vec<String> = crate::servers::mikrofs::list_entries_with_attrs()
        .into_iter()
        .map(|entry| entry.name)
        .filter(|name| name == &disk_name || name.starts_with(&prefix))
        .collect();
    names.sort_by(|a, b| b.matches('/').count().cmp(&a.matches('/').count()).then_with(|| b.len().cmp(&a.len())));

    for name in names {
        if crate::servers::mikrofs::exists(&name) {
            crate::servers::mikrofs::delete_file(&name).map_err(|_| SyscallError::EIO)?;
        }
    }
    Ok(())
}

pub(super) fn sync_tree_to_disk(path: &str) -> Result<(), SyscallError> {
    if !is_persistent_path(path) {
        return Ok(());
    }

    let info = {
        let fs = FILESYSTEM.lock();
        fs.stat(path).map_err(fs_error_to_syscall)?
    };

    match info.file_type {
        FileType::Regular => {
            let content = {
                let fs = FILESYSTEM.lock();
                fs.read_file(path).map_err(fs_error_to_syscall)?.to_vec()
            };
            sync_content_to_disk(path, &content)
        }
        FileType::Directory | FileType::MountPoint => {
            sync_parent_dirs_to_disk(path)?;
            sync_dir_to_disk(path)?;
            let children: Vec<String> = {
                let fs = FILESYSTEM.lock();
                fs.read_dir(path)
                    .map_err(fs_error_to_syscall)?
                    .iter()
                    .map(|entry| format!("{}/{}", path, entry.name))
                    .collect()
            };
            for child in children {
                sync_tree_to_disk(&child)?;
            }
            Ok(())
        }
        _ => Ok(()),
    }
}
