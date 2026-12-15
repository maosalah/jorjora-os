//! Path normalization and per-process cwd.
//!
//! Pure path policy: lexical normalization (`.`/`..`/empty-component collapsing),
//! resolving a possibly-relative user path against the caller's cwd, splitting a
//! path into parent+name, and the `PROCESS_CWDS` map that records each process's
//! working directory. No filesystem or disk access lives here — callers hand the
//! resolved path to the VFS.

use alloc::collections::BTreeMap;
use alloc::format;
use alloc::string::String;
use alloc::vec::Vec;
use lazy_static::lazy_static;
use spin::Mutex;

use crate::kernel::scheduler::ProcessId;

use super::abi::SyscallError;

lazy_static! {
    pub(super) static ref PROCESS_CWDS: Mutex<BTreeMap<ProcessId, String>> =
        Mutex::new(BTreeMap::new());
}

pub fn set_process_cwd(pid: ProcessId, cwd: &str) {
    PROCESS_CWDS.lock().insert(pid, normalize_path(cwd));
}

pub fn inherit_process_cwd(parent: ProcessId, child: ProcessId) {
    let cwd = cwd_for_pid(parent);
    set_process_cwd(child, &cwd);
}

pub(super) fn cwd_for_pid(pid: ProcessId) -> String {
    PROCESS_CWDS
        .lock()
        .get(&pid)
        .cloned()
        .unwrap_or_else(|| String::from("/"))
}

pub(super) fn normalize_path(path: &str) -> String {
    let mut components: Vec<&str> = Vec::new();
    for part in path.split('/') {
        match part {
            "" | "." => {}
            ".." => {
                components.pop();
            }
            _ => components.push(part),
        }
    }

    if components.is_empty() {
        String::from("/")
    } else {
        format!("/{}", components.join("/"))
    }
}

pub(super) fn resolve_path(pid: ProcessId, path: &str) -> String {
    if path.starts_with('/') {
        normalize_path(path)
    } else {
        let cwd = cwd_for_pid(pid);
        if cwd == "/" {
            normalize_path(&format!("/{}", path))
        } else {
            normalize_path(&format!("{}/{}", cwd, path))
        }
    }
}

pub(super) fn split_parent_name(path: &str) -> Result<(String, String), SyscallError> {
    let path = normalize_path(path);
    if path == "/" {
        return Err(SyscallError::EINVAL);
    }
    let Some(pos) = path.rfind('/') else {
        return Err(SyscallError::EINVAL);
    };
    let parent = if pos == 0 { String::from("/") } else { String::from(&path[..pos]) };
    let name = String::from(&path[pos + 1..]);
    if name.is_empty() {
        return Err(SyscallError::EINVAL);
    }
    Ok((parent, name))
}
