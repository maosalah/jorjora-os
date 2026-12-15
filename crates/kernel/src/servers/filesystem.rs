//! Virtual Filesystem Server - MikroOS
//! 
//! Enhanced VFS with mount support, file operations, and disk management

use alloc::string::{String, ToString};
use alloc::vec::Vec;
use alloc::collections::BTreeMap;
use alloc::format;
use spin::Mutex;
use lazy_static::lazy_static;

use super::{Service, ServiceState, ServiceInfo, ServiceError};
use crate::kernel::ipc::Message;
use crate::kernel::users::{FilePerm, GroupId, UserId, USER_MANAGER};

/// File type
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FileType {
    /// Regular file
    Regular,
    /// Directory
    Directory,
    /// Symbolic link
    Symlink,
    /// Block device
    BlockDevice,
    /// Character device
    CharDevice,
    /// Mount point
    MountPoint,
}

/// File permissions
#[derive(Debug, Clone, Copy)]
pub struct Permissions {
    pub read: bool,
    pub write: bool,
    pub execute: bool,
}

impl Default for Permissions {
    fn default() -> Self {
        Permissions {
            read: true,
            write: true,
            execute: false,
        }
    }
}

fn permissions_from_mode(mode: u16) -> Permissions {
    Permissions {
        read: mode & 0o400 != 0,
        write: mode & 0o200 != 0,
        execute: mode & 0o100 != 0,
    }
}

fn mode_from_permissions(perms: Permissions) -> u16 {
    let mut bits = 0u16;
    if perms.read { bits |= 0o444; }
    if perms.write { bits |= 0o222; }
    if perms.execute { bits |= 0o111; }
    bits
}

/// The credentials a VFS permission check is judged against.
struct Cred {
    /// Calling process (None = kernel-internal caller acting as the session).
    pid: Option<u64>,
    uid: UserId,
    gid: GroupId,
    groups: Vec<GroupId>,
}

/// Credentials of whoever is asking: the process whose syscall is running on
/// this CPU (its own effective uid/gid/groups), else — for kernel-internal
/// callers such as boot and the kernel shell — the login session. `None` when
/// neither exists (deny). Using the session for syscalls made every process
/// "whoever is logged in": root before login and during any `sudo`.
fn acting_cred() -> Option<Cred> {
    if let Some(pid) = crate::kernel::syscall::acting_pid() {
        if let Some(c) = crate::kernel::security::SECURITY.read().get_context(pid) {
            return Some(Cred { pid: Some(pid), uid: c.euid, gid: c.egid, groups: c.groups.clone() });
        }
    }
    let users = USER_MANAGER.lock();
    let sess = users.current_session()?;
    let gid = users.get_user_by_uid(sess.uid).map(|u| u.primary_gid).unwrap_or(0);
    let groups = users.groups_for_uid(sess.uid).iter().map(|g| g.gid).collect();
    Some(Cred { pid: None, uid: sess.euid, gid, groups })
}

fn current_identity() -> (UserId, GroupId) {
    acting_cred().map_or((u32::MAX, u32::MAX), |c| (c.uid, c.gid))
}

/// Mode-bit check for the acting credentials. Supplementary groups count:
/// membership in the file's group selects the group bits.
fn allowed(info: &FileInfo, read: bool, write: bool, exec: bool) -> bool {
    let Some(c) = acting_cred() else { return false };
    let gid = if c.gid == info.owner_gid || c.groups.contains(&info.owner_gid) { info.owner_gid } else { c.gid };
    let ok = FilePerm(info.mode).check(c.uid, gid, info.owner_uid, info.owner_gid, read, write, exec);
    if !ok {
        if let Some(pid) = c.pid {
            crate::serial_println!(
                "[fsperm] DENY pid={} uid={} {}{}{} {} (mode {:o} owner {}:{})",
                pid, c.uid,
                if read { "r" } else { "" }, if write { "w" } else { "" }, if exec { "x" } else { "" },
                info.path, info.mode, info.owner_uid, info.owner_gid
            );
        }
    }
    ok
}

fn can_read(info: &FileInfo) -> bool {
    allowed(info, true, false, false)
}

fn can_write(info: &FileInfo) -> bool {
    allowed(info, false, true, false)
}

fn can_exec(info: &FileInfo) -> bool {
    allowed(info, false, false, true)
}

fn can_change_metadata(info: &FileInfo) -> bool {
    acting_cred().map_or(false, |c| c.uid == 0 || c.uid == info.owner_uid)
}

/// File metadata
#[derive(Debug, Clone)]
pub struct FileInfo {
    pub name: String,
    pub path: String,
    pub file_type: FileType,
    pub size: u64,
    pub permissions: Permissions,
    pub mode: u16,
    pub owner_uid: UserId,
    pub owner_gid: GroupId,
    pub hidden: bool,
    pub locked: bool,
    pub tags: Vec<String>,
}

impl FileInfo {
    /// The attributes MikroFS persists for this node — including the full
    /// mode and owner, so permissions survive a reboot unchanged.
    pub fn to_disk_attrs(&self) -> crate::servers::mikrofs::FileAttributes {
        crate::servers::mikrofs::FileAttributes {
            hidden: self.hidden,
            locked: self.locked,
            read: self.permissions.read,
            write: self.permissions.write,
            execute: self.permissions.execute,
            tags: self.tags.clone(),
            owner: Some(crate::servers::mikrofs::FileOwner {
                mode: self.mode,
                uid: self.owner_uid,
                gid: self.owner_gid,
            }),
        }
    }
}

/// VFS node
#[derive(Debug, Clone)]
pub struct VfsNode {
    pub info: FileInfo,
    pub content: Vec<u8>,
    pub children: Vec<String>,
    pub mounted_fs: Option<u32>,
    /// Hardlink redirect: `Some(canonical_path)` means this name shares the
    /// canonical node's content (a transparent hardlink). `None` for a normal
    /// node (which may itself be the canonical of one or more hardlinks).
    pub hardlink_to: Option<String>,
}

impl VfsNode {
    fn set_owner(&mut self, uid: UserId, gid: GroupId) {
        self.info.owner_uid = uid;
        self.info.owner_gid = gid;
    }

    fn set_mode(&mut self, mode: u16) {
        self.info.mode = mode & 0o777;
        self.info.permissions = permissions_from_mode(self.info.mode);
    }

    pub fn new_file(name: &str, path: &str) -> Self {
        let hidden = name.starts_with('.');
        let (owner_uid, owner_gid) = current_identity();
        let mode = FilePerm::DEFAULT_FILE.0;
        VfsNode {
            info: FileInfo {
                name: String::from(name),
                path: String::from(path),
                file_type: FileType::Regular,
                size: 0,
                permissions: Permissions::default(),
                mode,
                owner_uid,
                owner_gid,
                hidden,
                locked: false,
                tags: Vec::new(),
            },
            content: Vec::new(),
            children: Vec::new(),
            mounted_fs: None,
            hardlink_to: None,
        }
    }

    pub fn new_dir(name: &str, path: &str) -> Self {
        let hidden = name.starts_with('.');
        let (owner_uid, owner_gid) = current_identity();
        let mode = FilePerm::DEFAULT_DIR.0;
        VfsNode {
            info: FileInfo {
                name: String::from(name),
                path: String::from(path),
                file_type: FileType::Directory,
                size: 0,
                permissions: permissions_from_mode(mode),
                mode,
                owner_uid,
                owner_gid,
                hidden,
                locked: false,
                tags: Vec::new(),
            },
            content: Vec::new(),
            children: Vec::new(),
            mounted_fs: None,
            hardlink_to: None,
        }
    }

    pub fn new_symlink(name: &str, path: &str, target: &str) -> Self {
        let hidden = name.starts_with('.');
        let (owner_uid, owner_gid) = current_identity();
        let mode = FilePerm::new(7, 7, 7).0;
        VfsNode {
            info: FileInfo {
                name: String::from(name),
                path: String::from(path),
                file_type: FileType::Symlink,
                size: target.len() as u64,
                permissions: permissions_from_mode(mode),
                mode,
                owner_uid,
                owner_gid,
                hidden,
                locked: false,
                tags: Vec::new(),
            },
            content: target.as_bytes().to_vec(),
            children: Vec::new(),
            mounted_fs: None,
            hardlink_to: None,
        }
    }

    pub fn new_device(name: &str, path: &str, is_block: bool) -> Self {
        let mode = FilePerm::new(6, 0, 0).0;
        VfsNode {
            info: FileInfo {
                name: String::from(name),
                path: String::from(path),
                file_type: if is_block { FileType::BlockDevice } else { FileType::CharDevice },
                size: 0,
                permissions: permissions_from_mode(mode),
                mode,
                owner_uid: 0,
                owner_gid: 0,
                hidden: false,
                locked: false,
                tags: Vec::new(),
            },
            content: Vec::new(),
            children: Vec::new(),
            mounted_fs: None,
            hardlink_to: None,
        }
    }
}

/// Mount info
#[derive(Debug, Clone)]
pub struct MountInfo {
    pub mount_point: String,
    pub device: String,
    pub fs_type: String,
    pub readonly: bool,
    pub fs_id: u32,
    pub total_size: u64,
    pub used_size: u64,
}

/// Disk info
#[derive(Debug, Clone)]
pub struct DiskInfo {
    pub name: String,
    pub path: String,
    pub sectors: u64,
    pub sector_size: u32,
    pub model: String,
    pub mounted: bool,
}

/// Virtual Filesystem
pub struct VirtualFilesystem {
    nodes: BTreeMap<String, VfsNode>,
    mounts: Vec<MountInfo>,
    disks: Vec<DiskInfo>,
    next_fs_id: u32,
    state: ServiceState,
}

impl VirtualFilesystem {
    pub fn new() -> Self {
        let mut vfs = VirtualFilesystem {
            nodes: BTreeMap::new(),
            mounts: Vec::new(),
            disks: Vec::new(),
            next_fs_id: 1,
            state: ServiceState::Stopped,
        };
        vfs.create_initial_structure();
        vfs.detect_disks();
        vfs
    }

    fn create_initial_structure(&mut self) {
        self.nodes.insert(String::from("/"), VfsNode::new_dir("/", "/"));
        
        // macOS-style top-level layout (see architecture.md §2.1). /System and
        // /Applications hold executables, populated (read-only, resident) by
        // install_programs(); /Users holds home directories; /Library /Volumes
        // /Developer /Recovery are the mutable "Data volume" served by the Ring-3
        // fsd. The rest (/etc /var /tmp /dev /sys /proc /mnt /root) are hidden
        // system directories required by the kernel.
        let dirs = [
            ("/System", "System"), ("/Applications", "Applications"),
            ("/Users", "Users"), ("/Users/user", "user"),
            ("/Library", "Library"), ("/Volumes", "Volumes"),
            ("/Developer", "Developer"), ("/Recovery", "Recovery"),
            ("/etc", "etc"), ("/root", "root"),
            ("/var", "var"), ("/var/log", "log"), ("/tmp", "tmp"),
            ("/dev", "dev"), ("/sys", "sys"), ("/proc", "proc"), ("/mnt", "mnt"),
        ];

        for (path, name) in dirs {
            let mut node = VfsNode::new_dir(name, path);
            if path == "/Users/user" {
                node.set_owner(1000, 100);
                node.set_mode(FilePerm::DEFAULT_DIR.0);
            } else if path == "/root" {
                node.set_mode(0o700);
            } else if path == "/tmp" {
                node.set_mode(0o777);
            }
            self.nodes.insert(String::from(path), node);
        }

        let devices = [
            ("/dev/null", "null", false), ("/dev/zero", "zero", false),
            ("/dev/random", "random", false), ("/dev/console", "console", false),
            ("/dev/tty0", "tty0", false), ("/dev/hda", "hda", true),
            ("/dev/hda1", "hda1", true), ("/dev/hdb", "hdb", true),
        ];

        for (path, name, is_block) in devices {
            self.nodes.insert(String::from(path), VfsNode::new_device(name, path, is_block));
        }
    }

    /// Mirror the block-device registry (`drivers::blockdev`) into `disks`:
    /// every real disk and partition, with its true size and model. Only
    /// reads the registry once it has been probed (at ATA init), so building
    /// the VFS never triggers controller bring-up itself.
    fn detect_disks(&mut self) {
        if !crate::drivers::blockdev::is_probed() {
            return;
        }
        self.refresh_disks();
    }

    /// Re-read the block-device registry, keeping the `mounted` flags.
    pub fn refresh_disks(&mut self) {
        let devs = crate::drivers::blockdev::devices();
        let mut disks = Vec::with_capacity(devs.len());
        for d in devs {
            let path = format!("/dev/{}", d.name());
            let mounted = self.mounts.iter().any(|m| m.device == path);
            disks.push(DiskInfo {
                name: String::from(d.name()),
                path,
                sectors: d.sector_count(),
                sector_size: d.sector_size(),
                model: String::from(d.model()),
                mounted,
            });
        }
        self.disks = disks;
    }

    /// True if `path` lies inside a read-only mount (FAT volumes).
    pub fn in_readonly_mount(&self, path: &str) -> bool {
        self.mounts.iter().any(|m| {
            m.readonly && (path == m.mount_point || (path.starts_with(&m.mount_point) && path.as_bytes().get(m.mount_point.len()) == Some(&b'/')))
        })
    }

    pub fn create_file(&mut self, path: &str, name: &str) -> Result<(), FsError> {
        let full_path = normalize_path(&format!("{}/{}", path, name));
        if self.nodes.contains_key(&full_path) {
            return Err(FsError::AlreadyExists);
        }
        let parent = get_parent_path(&full_path);
        if self.in_readonly_mount(&parent) { return Err(FsError::PermissionDenied); }
        match self.nodes.get(&parent) {
            Some(parent_node) if can_write(&parent_node.info) => {}
            Some(_) => return Err(FsError::PermissionDenied),
            None => return Err(FsError::NotFound),
        }
        self.nodes.insert(full_path.clone(), VfsNode::new_file(name, &full_path));
        Ok(())
    }

    /// Create a symbolic link at `dir/name` pointing at `target` (the target is
    /// stored verbatim and resolved lazily by `realpath`).
    pub fn create_symlink(&mut self, dir: &str, name: &str, target: &str) -> Result<(), FsError> {
        let full_path = normalize_path(&format!("{}/{}", dir, name));
        if self.nodes.contains_key(&full_path) {
            return Err(FsError::AlreadyExists);
        }
        let parent = get_parent_path(&full_path);
        if self.in_readonly_mount(&parent) { return Err(FsError::PermissionDenied); }
        match self.nodes.get(&parent) {
            Some(parent_node) if can_write(&parent_node.info) => {}
            Some(_) => return Err(FsError::PermissionDenied),
            None => return Err(FsError::NotFound),
        }
        self.nodes.insert(full_path.clone(), VfsNode::new_symlink(name, &full_path, target));
        if let Some(p) = self.nodes.get_mut(&parent) {
            if !p.children.contains(&full_path) {
                p.children.push(full_path.clone());
            }
        }
        Ok(())
    }

    // ── Hardlinks ─────────────────────────────────────────────────────────────
    //
    // The VFS is path-keyed with inline content, so hardlinks use a canonical
    // node + redirect: a hardlink name is a transparent `Regular` node whose
    // `hardlink_to` points at the canonical node that holds the shared content.
    // All content ops resolve to the canonical first, so edits are visible
    // through every name; `delete` promotes a surviving link so data outlives
    // the canonical (true hardlink semantics).

    /// One-hop resolution of a (already normalized) path to its canonical node.
    fn resolve_hardlink(&self, path: &str) -> String {
        if let Some(node) = self.nodes.get(path) {
            if let Some(canonical) = &node.hardlink_to {
                return normalize_path(canonical);
            }
        }
        String::from(path)
    }

    /// Public: the canonical storage path for `path` (unchanged if not a hardlink).
    pub fn canonical_path(&self, path: &str) -> String {
        self.resolve_hardlink(&normalize_path(path))
    }

    /// Whether `path` is a hardlink (a redirect to a canonical node).
    pub fn is_hardlink(&self, path: &str) -> bool {
        self.nodes.get(&normalize_path(path)).map_or(false, |n| n.hardlink_to.is_some())
    }

    /// If `path` is a hardlink, the canonical path it redirects to.
    pub fn hardlink_target(&self, path: &str) -> Option<String> {
        self.nodes.get(&normalize_path(path)).and_then(|n| n.hardlink_to.clone())
    }

    /// Link count for the inode behind `path` (1 canonical + N redirects).
    pub fn link_count(&self, path: &str) -> u32 {
        let canonical = self.canonical_path(path);
        let base = if self.nodes.contains_key(&canonical) { 1 } else { 0 };
        let links = self.nodes.values()
            .filter(|n| n.hardlink_to.as_deref() == Some(canonical.as_str()))
            .count() as u32;
        base + links
    }

    /// Create a hardlink at `dir/name` to an existing regular file `target`.
    pub fn create_hardlink(&mut self, dir: &str, name: &str, target: &str) -> Result<(), FsError> {
        let full_path = normalize_path(&format!("{}/{}", dir, name));
        if self.nodes.contains_key(&full_path) {
            return Err(FsError::AlreadyExists);
        }
        // Resolve the target to its canonical (no hardlink chains).
        let canonical = self.canonical_path(target);
        match self.nodes.get(&canonical) {
            // Only regular files can be hardlinked (no dirs/symlinks, POSIX).
            Some(n) if n.info.file_type == FileType::Regular && n.hardlink_to.is_none() => {}
            Some(_) => return Err(FsError::NotAFile),
            None => return Err(FsError::NotFound),
        }
        let parent = get_parent_path(&full_path);
        if self.in_readonly_mount(&parent) { return Err(FsError::PermissionDenied); }
        match self.nodes.get(&parent) {
            Some(parent_node) if can_write(&parent_node.info) => {}
            Some(_) => return Err(FsError::PermissionDenied),
            None => return Err(FsError::NotFound),
        }
        // The link is a transparent regular file redirecting to the canonical.
        let mut node = VfsNode::new_file(name, &full_path);
        node.hardlink_to = Some(canonical.clone());
        if let Some(c) = self.nodes.get(&canonical) {
            node.info.size = c.info.size;
            node.info.mode = c.info.mode;
            node.info.permissions = c.info.permissions.clone();
            node.info.owner_uid = c.info.owner_uid;
            node.info.owner_gid = c.info.owner_gid;
        }
        self.nodes.insert(full_path.clone(), node);
        if let Some(p) = self.nodes.get_mut(&parent) {
            if !p.children.contains(&full_path) {
                p.children.push(full_path.clone());
            }
        }
        Ok(())
    }

    /// Plan for mirroring a hardlink promotion to disk when `path` (a canonical
    /// with surviving links) is about to be deleted: (promoted_path, its content,
    /// the other links to repoint). `None` when no promotion is needed.
    pub fn hardlink_promotion_plan(&self, path: &str) -> Option<(String, Vec<u8>, Vec<String>)> {
        let path = normalize_path(path);
        let node = self.nodes.get(&path)?;
        if node.hardlink_to.is_some() || node.info.file_type != FileType::Regular {
            return None;
        }
        let mut redirects: Vec<String> = self.nodes.iter()
            .filter(|(_, n)| n.hardlink_to.as_deref() == Some(path.as_str()))
            .map(|(p, _)| p.clone())
            .collect();
        redirects.sort();
        let promoted = redirects.first()?.clone();
        let content = node.content.clone();
        let others = redirects.into_iter().skip(1).collect();
        Some((promoted, content, others))
    }

    /// Read a symlink's target (no following). Errors if not a symlink.
    pub fn read_link(&self, path: &str) -> Result<String, FsError> {
        let path = normalize_path(path);
        match self.nodes.get(&path) {
            Some(node) if node.info.file_type == FileType::Symlink => {
                Ok(String::from_utf8_lossy(&node.content).into_owned())
            }
            Some(_) => Err(FsError::NotAFile),
            None => Err(FsError::NotFound),
        }
    }

    /// Resolve a path, following any symbolic links component-by-component.
    ///
    /// Additive: for paths containing no symlinks this returns the normalized
    /// path unchanged. A bounded hop count prevents infinite symlink loops; a
    /// dangling/nonexistent component is left as-is so the caller's lookup fails
    /// naturally. Absolute targets jump; relative targets resolve against the
    /// link's own directory.
    pub fn realpath(&self, path: &str) -> String {
        let norm = normalize_path(path);
        let mut result = String::from("/");
        let mut hops = 0u32;
        for comp in norm.split('/').filter(|s| !s.is_empty()) {
            let mut cand = if result == "/" {
                format!("/{}", comp)
            } else {
                format!("{}/{}", result, comp)
            };
            // Follow a chain of symlinks at this position.
            let mut guard = 0u32;
            while let Some(node) = self.nodes.get(&cand) {
                if node.info.file_type != FileType::Symlink {
                    break;
                }
                if guard >= 8 || hops >= 40 {
                    break; // loop / runaway guard
                }
                guard += 1;
                hops += 1;
                let target = String::from_utf8_lossy(&node.content).into_owned();
                cand = if target.starts_with('/') {
                    normalize_path(&target)
                } else {
                    let parent = get_parent_path(&cand);
                    normalize_path(&format!("{}/{}", parent, target))
                };
            }
            result = cand;
        }
        result
    }

    pub fn create_dir(&mut self, path: &str, name: &str) -> Result<(), FsError> {
        let full_path = normalize_path(&format!("{}/{}", path, name));
        if self.nodes.contains_key(&full_path) {
            return Err(FsError::AlreadyExists);
        }
        let parent = get_parent_path(&full_path);
        if self.in_readonly_mount(&parent) { return Err(FsError::PermissionDenied); }
        match self.nodes.get(&parent) {
            Some(parent_node) if can_write(&parent_node.info) => {}
            Some(_) => return Err(FsError::PermissionDenied),
            None => return Err(FsError::NotFound),
        }
        self.nodes.insert(full_path.clone(), VfsNode::new_dir(name, &full_path));
        Ok(())
    }

    pub fn create_dir_all(&mut self, path: &str) -> Result<(), FsError> {
        let path = normalize_path(path);
        let parts: Vec<&str> = path.split('/').filter(|s| !s.is_empty()).collect();
        let mut current = String::new();
        for part in parts {
            current = format!("{}/{}", current, part);
            if !self.nodes.contains_key(&current) {
                let parent = get_parent_path(&current);
                if self.in_readonly_mount(&parent) { return Err(FsError::PermissionDenied); }
                match self.nodes.get(&parent) {
                    Some(parent_node) if can_write(&parent_node.info) => {}
                    Some(_) => return Err(FsError::PermissionDenied),
                    None => return Err(FsError::NotFound),
                }
                self.nodes.insert(current.clone(), VfsNode::new_dir(part, &current));
            }
        }
        Ok(())
    }

    pub fn read_file(&self, path: &str) -> Result<&[u8], FsError> {
        let path = self.resolve_hardlink(&normalize_path(path));
        match self.nodes.get(&path) {
            Some(node) if node.info.file_type == FileType::Regular => {
                if can_read(&node.info) {
                    Ok(&node.content)
                } else {
                    Err(FsError::PermissionDenied)
                }
            }
            Some(_) => Err(FsError::NotAFile),
            None => Err(FsError::NotFound),
        }
    }

    pub fn write_file(&mut self, path: &str, content: &[u8]) -> Result<(), FsError> {
        let path = self.resolve_hardlink(&normalize_path(path));
        match self.nodes.get_mut(&path) {
            Some(node) if node.info.file_type == FileType::Regular => {
                if node.info.locked || !can_write(&node.info) {
                    return Err(FsError::PermissionDenied);
                }
                node.content = content.to_vec();
                node.info.size = content.len() as u64;
                Ok(())
            }
            Some(_) => Err(FsError::NotAFile),
            None => Err(FsError::NotFound),
        }
    }

    pub fn append_file(&mut self, path: &str, content: &[u8]) -> Result<(), FsError> {
        let path = self.resolve_hardlink(&normalize_path(path));
        match self.nodes.get_mut(&path) {
            Some(node) if node.info.file_type == FileType::Regular => {
                if node.info.locked || !can_write(&node.info) {
                    return Err(FsError::PermissionDenied);
                }
                node.content.extend_from_slice(content);
                node.info.size = node.content.len() as u64;
                Ok(())
            }
            Some(_) => Err(FsError::NotAFile),
            None => Err(FsError::NotFound),
        }
    }

    pub fn read_dir(&self, path: &str) -> Result<Vec<FileInfo>, FsError> {
        let path = normalize_path(path);
        let path_prefix = if path == "/" { String::from("/") } else { format!("{}/", path) };
        
        match self.nodes.get(&path) {
            Some(node) if node.info.file_type == FileType::Directory || 
                         node.info.file_type == FileType::MountPoint => {
                if !can_read(&node.info) || !can_exec(&node.info) {
                    return Err(FsError::PermissionDenied);
                }
            }
            Some(_) => return Err(FsError::NotADirectory),
            None => return Err(FsError::NotFound),
        }
        
        let mut entries = Vec::new();
        for (node_path, node) in &self.nodes {
            if node_path == &path { continue; }
            
            if path == "/" {
                let relative = node_path.trim_start_matches('/');
                if !relative.contains('/') && !relative.is_empty() {
                    entries.push(node.info.clone());
                }
            } else if node_path.starts_with(&path_prefix) {
                let relative = &node_path[path_prefix.len()..];
                if !relative.contains('/') && !relative.is_empty() {
                    entries.push(node.info.clone());
                }
            }
        }
        entries.sort_by(|a, b| a.name.cmp(&b.name));
        Ok(entries)
    }

    pub fn delete(&mut self, path: &str) -> Result<(), FsError> {
        let path = normalize_path(path);
        if path == "/" { return Err(FsError::PermissionDenied); }
        
        if let Some(node) = self.nodes.get(&path) {
            if node.info.locked || !can_write(&node.info) {
                return Err(FsError::PermissionDenied);
            }
            if node.info.file_type == FileType::Directory {
                let prefix = format!("{}/", path);
                for node_path in self.nodes.keys() {
                    if node_path.starts_with(&prefix) {
                        return Err(FsError::DirectoryNotEmpty);
                    }
                }
            }
        }
        // Hardlink promotion: if we're removing a canonical node that still has
        // links, move its content into a surviving link (which becomes the new
        // canonical) and repoint the rest, so the data outlives this name.
        if let Some((promoted, content, others)) = self.hardlink_promotion_plan(&path) {
            let size = content.len() as u64;
            if let Some(pn) = self.nodes.get_mut(&promoted) {
                pn.content = content;
                pn.info.size = size;
                pn.hardlink_to = None;
            }
            for other in others {
                if let Some(on) = self.nodes.get_mut(&other) {
                    on.hardlink_to = Some(promoted.clone());
                }
            }
        }
        self.nodes.remove(&path).ok_or(FsError::NotFound)?;
        Ok(())
    }

    pub fn remove(&mut self, path: &str) -> Result<(), FsError> { self.delete(path) }

    pub fn delete_recursive(&mut self, path: &str) -> Result<(), FsError> {
        let path = normalize_path(path);
        if path == "/" { return Err(FsError::PermissionDenied); }

        match self.nodes.get(&path) {
            Some(node) if can_write(&node.info) => {}
            Some(_) => return Err(FsError::PermissionDenied),
            None => return Err(FsError::NotFound),
        }
        
        let prefix = format!("{}/", path);
        let to_delete: Vec<String> = self.nodes.keys()
            .filter(|p| p.starts_with(&prefix) || *p == &path)
            .cloned().collect();
        for p in to_delete { self.nodes.remove(&p); }
        Ok(())
    }

    pub fn rename(&mut self, old_path: &str, new_path: &str) -> Result<(), FsError> {
        let old_path = normalize_path(old_path);
        let new_path = normalize_path(new_path);
        
        if !self.nodes.contains_key(&old_path) { return Err(FsError::NotFound); }
        if self.nodes.contains_key(&new_path) { return Err(FsError::AlreadyExists); }
        let old_prefix = format!("{}/", old_path);
        if new_path.starts_with(&old_prefix) {
            return Err(FsError::PermissionDenied);
        }
        if let Some(node) = self.nodes.get(&old_path) {
            if node.info.locked || !can_write(&node.info) {
                return Err(FsError::PermissionDenied);
            }
        }
        let new_parent = get_parent_path(&new_path);
        if self.in_readonly_mount(&new_parent) || self.in_readonly_mount(&old_path) {
            return Err(FsError::PermissionDenied);
        }
        match self.nodes.get(&new_parent) {
            Some(parent_node) if can_write(&parent_node.info) => {}
            Some(_) => return Err(FsError::PermissionDenied),
            None => return Err(FsError::NotFound),
        }

        let is_directory = self.nodes.get(&old_path)
            .map(|node| node.info.file_type == FileType::Directory || node.info.file_type == FileType::MountPoint)
            .unwrap_or(false);
        let child_paths: Vec<String> = if is_directory {
            self.nodes.keys()
                .filter(|path| path.starts_with(&old_prefix))
                .cloned()
                .collect()
        } else {
            Vec::new()
        };
        for child_path in &child_paths {
            let suffix = &child_path[old_path.len()..];
            let target = format!("{}{}", new_path, suffix);
            if self.nodes.contains_key(&target) && !target.starts_with(&old_prefix) {
                return Err(FsError::AlreadyExists);
            }
        }
        
        if let Some(mut node) = self.nodes.remove(&old_path) {
            if let Some(name) = new_path.rsplit('/').next() {
                node.info.name = String::from(name);
            }
            node.info.path = new_path.clone();
            self.nodes.insert(new_path.clone(), node);
        }

        for child_path in child_paths {
            if let Some(mut node) = self.nodes.remove(&child_path) {
                let suffix = &child_path[old_path.len()..];
                let target = format!("{}{}", new_path, suffix);
                node.info.path = target.clone();
                self.nodes.insert(target, node);
            }
        }
        Ok(())
    }

    pub fn copy(&mut self, src: &str, dst: &str) -> Result<(), FsError> {
        let src = normalize_path(src);
        let dst = normalize_path(dst);
        
        let source = self.nodes.get(&src).ok_or(FsError::NotFound)?;
        if source.info.file_type != FileType::Regular { return Err(FsError::NotAFile); }
        if self.nodes.contains_key(&dst) { return Err(FsError::AlreadyExists); }
        
        let mut new_node = source.clone();
        if let Some(name) = dst.rsplit('/').next() {
            new_node.info.name = String::from(name);
        }
        new_node.info.path = dst.clone();
        self.nodes.insert(dst, new_node);
        Ok(())
    }

    pub fn exists(&self, path: &str) -> bool {
        self.nodes.contains_key(&normalize_path(path))
    }

    pub fn stat(&self, path: &str) -> Result<FileInfo, FsError> {
        // Resolve hardlinks so the shared (canonical) size/mode/owner is reported.
        let path = self.resolve_hardlink(&normalize_path(path));
        self.nodes.get(&path).map(|n| n.info.clone()).ok_or(FsError::NotFound)
    }

    pub fn open_file(&self, path: &str, read: bool, write: bool) -> Result<FileInfo, FsError> {
        let path = self.resolve_hardlink(&normalize_path(path));
        match self.nodes.get(&path) {
            Some(node) if node.info.file_type == FileType::Regular => {
                if read && !can_read(&node.info) {
                    return Err(FsError::PermissionDenied);
                }
                if write && (node.info.locked || !can_write(&node.info)) {
                    return Err(FsError::PermissionDenied);
                }
                Ok(node.info.clone())
            }
            Some(_) => Err(FsError::NotAFile),
            None => Err(FsError::NotFound),
        }
    }

    pub fn snapshot_for_write(&self, path: &str) -> Result<Vec<u8>, FsError> {
        let path = self.resolve_hardlink(&normalize_path(path));
        match self.nodes.get(&path) {
            Some(node) if node.info.file_type == FileType::Regular => {
                if node.info.locked || !can_write(&node.info) {
                    return Err(FsError::PermissionDenied);
                }
                Ok(node.content.clone())
            }
            Some(_) => Err(FsError::NotAFile),
            None => Err(FsError::NotFound),
        }
    }

    /// Mount a block device. Only FAT12/16/32 is supported (read-only, the
    /// `readonly` argument is forced on); `fs_type` may be "fat"/"vfat"/
    /// "msdos" or "auto"/"" (probe). `device` is a registry name (`sata0p1`)
    /// or its `/dev/` path. An empty `mount_point` means `/Volumes/<label>`
    /// (or `/Volumes/<device>`); a missing mount point under `/Volumes` or
    /// `/mnt` is created.
    ///
    /// The volume's directory tree is walked once and materialized as VFS
    /// nodes (mode 0555/0444, owner root, `locked`), file contents included up
    /// to a per-file / per-mount budget (`FAT_FILE_MAX` / `FAT_MOUNT_BUDGET`).
    /// Files over budget are listed with size 0 and the tag `fat:not-loaded`.
    pub fn mount(&mut self, device: &str, mount_point: &str, fs_type: &str, readonly: bool) -> Result<(), FsError> {
        let _ = readonly; // FAT support is read-only
        if !matches!(fs_type, "" | "auto" | "fat" | "vfat" | "msdos" | "fat12" | "fat16" | "fat32") {
            return Err(FsError::IoError);
        }
        let dev = crate::drivers::blockdev::find(device).ok_or(FsError::DeviceNotFound)?;
        let dev_path = format!("/dev/{}", dev.name());
        if self.mounts.iter().any(|m| m.device == dev_path) {
            return Err(FsError::DeviceBusy);
        }
        let vol = crate::servers::fat::FatVolume::open(dev.clone()).ok_or(FsError::IoError)?;

        let mount_point = if mount_point.is_empty() {
            let base = if vol.label().is_empty() { String::from(dev.name()) } else { String::from(vol.label()) };
            let clean: String = base.chars().map(|c| if c == '/' || c == '\\' { '_' } else { c }).collect();
            format!("/Volumes/{}", clean)
        } else {
            normalize_path(mount_point)
        };
        if mount_point == "/" {
            return Err(FsError::PermissionDenied);
        }
        if self.mounts.iter().any(|m| m.mount_point == mount_point) {
            return Err(FsError::AlreadyMounted);
        }
        match self.nodes.get(&mount_point) {
            Some(node) if node.info.file_type == FileType::Directory => {
                // Refuse to shadow existing content: the mount point must be empty.
                let prefix = format!("{}/", mount_point);
                if self.nodes.keys().any(|k| k.starts_with(&prefix)) {
                    return Err(FsError::DirectoryNotEmpty);
                }
            }
            Some(_) => return Err(FsError::NotADirectory),
            None => {
                let parent = get_parent_path(&mount_point);
                if parent != "/Volumes" && parent != "/mnt" {
                    return Err(FsError::NotFound);
                }
                if !self.nodes.contains_key(&parent) {
                    let pname = String::from(&parent[1..]);
                    self.nodes.insert(parent.clone(), VfsNode::new_dir(&pname, &parent));
                }
                let name = String::from(&mount_point[parent.len() + 1..]);
                self.nodes.insert(mount_point.clone(), VfsNode::new_dir(&name, &mount_point));
            }
        }

        // Materialize the tree into a scratch map first so a read error leaves
        // the VFS untouched.
        let mut staged: Vec<(String, VfsNode)> = Vec::new();
        let mut budget = FAT_MOUNT_BUDGET;
        let root = vol.read_root().map_err(|e| {
            crate::serial_println!("[fat] mount {}: {}", dev.name(), e);
            FsError::IoError
        })?;
        let mut stack: Vec<(String, Vec<crate::servers::fat::FatEntry>, usize)> = alloc::vec![(mount_point.clone(), root, 0)];
        let mut files = 0usize;
        let mut dirs = 0usize;
        while let Some((dir, entries, depth)) = stack.pop() {
            for e in entries {
                let path = format!("{}/{}", dir, e.name);
                if e.is_dir {
                    let mut node = VfsNode::new_dir(&e.name, &path);
                    fat_node_attrs(&mut node, &e, true);
                    staged.push((path.clone(), node));
                    dirs += 1;
                    if depth < 32 {
                        match vol.read_dir(&e) {
                            Ok(children) => stack.push((path, children, depth + 1)),
                            Err(err) => crate::serial_println!("[fat] {}: {}", path, err),
                        }
                    }
                } else {
                    let mut node = VfsNode::new_file(&e.name, &path);
                    fat_node_attrs(&mut node, &e, false);
                    let size = e.size as usize;
                    if size <= FAT_FILE_MAX && size <= budget {
                        match vol.read_file(&e, FAT_FILE_MAX) {
                            Ok(data) => {
                                budget -= data.len();
                                node.info.size = data.len() as u64;
                                node.content = data;
                            }
                            Err(err) => {
                                crate::serial_println!("[fat] {}: {}", path, err);
                                node.info.tags.push(String::from("fat:read-error"));
                            }
                        }
                    } else {
                        node.info.tags.push(String::from("fat:not-loaded"));
                    }
                    staged.push((path, node));
                    files += 1;
                }
            }
        }

        let fs_id = self.next_fs_id;
        self.next_fs_id += 1;
        let total_size = vol.total_bytes();
        let used = (FAT_MOUNT_BUDGET - budget) as u64;
        for (p, n) in staged {
            self.nodes.insert(p, n);
        }
        if let Some(node) = self.nodes.get_mut(&mount_point) {
            node.mounted_fs = Some(fs_id);
            node.info.file_type = FileType::MountPoint;
            node.info.owner_uid = 0;
            node.info.owner_gid = 0;
            node.set_mode(0o555);
        }
        let fs_name = format!("fat{}", vol.fat_bits());
        self.mounts.push(MountInfo {
            mount_point: mount_point.clone(),
            device: dev_path.clone(),
            fs_type: fs_name.clone(),
            readonly: true,
            fs_id,
            total_size,
            used_size: used,
        });
        register_kernel_volume(&mount_point);
        let _ = crate::servers::mount::mount(
            &dev_path, &mount_point, &fs_name,
            crate::servers::mount::MountFlags::READ_ONLY | crate::servers::mount::MountFlags::NO_EXEC,
            total_size,
        );
        self.refresh_disks();
        crate::serial_println!(
            "[fat] mounted {} ({} \"{}\") on {}: {} dirs, {} files, {} KiB loaded",
            dev_path, fs_name, vol.label(), mount_point, dirs, files, used / 1024
        );
        Ok(())
    }

    /// The mount point most recently mounted from `device` (for callers that
    /// let `mount` choose it).
    pub fn mount_point_of(&self, device: &str) -> Option<String> {
        let n = device.strip_prefix("/dev/").unwrap_or(device);
        let path = format!("/dev/{}", n);
        self.mounts.iter().rev().find(|m| m.device == path).map(|m| m.mount_point.clone())
    }

    pub fn unmount(&mut self, mount_point: &str) -> Result<(), FsError> {
        let mount_point = normalize_path(mount_point);
        let i = self.mounts.iter().position(|m| m.mount_point == mount_point).ok_or(FsError::NotMounted)?;
        let mount = self.mounts.remove(i);
        if let Some(disk) = self.disks.iter_mut().find(|d| d.path == mount.device) {
            disk.mounted = false;
        }
        let prefix = format!("{}/", mount_point);
        let to_remove: Vec<String> = self.nodes.keys().filter(|p| p.starts_with(&prefix)).cloned().collect();
        for path in &to_remove {
            self.nodes.remove(path);
        }
        // Mount points created by `mount` under /Volumes go away with it.
        if get_parent_path(&mount_point) == "/Volumes" {
            self.nodes.remove(&mount_point);
        } else if let Some(node) = self.nodes.get_mut(&mount_point) {
            node.mounted_fs = None;
            node.info.file_type = FileType::Directory;
        }
        unregister_kernel_volume(&mount_point);
        let _ = crate::servers::mount::umount(&mount_point);
        flock_drop_prefix(&mount_point);
        crate::serial_println!("[fat] unmounted {} ({} nodes dropped)", mount_point, to_remove.len());
        Ok(())
    }

    pub fn list_mounts(&self) -> &[MountInfo] { &self.mounts }
    pub fn list_disks(&self) -> &[DiskInfo] { &self.disks }
    pub fn get_disk(&self, name: &str) -> Option<&DiskInfo> {
        self.disks.iter().find(|d| d.name == name || d.path == name)
    }
    pub fn file_count(&self) -> usize {
        self.nodes.values().filter(|n| n.info.file_type == FileType::Regular).count()
    }
    pub fn dir_count(&self) -> usize {
        self.nodes.values().filter(|n| n.info.file_type == FileType::Directory).count()
    }

    // === File Attributes ===

    /// Set file/directory as hidden
    pub fn set_hidden(&mut self, path: &str, hidden: bool) -> Result<(), FsError> {
        let path = normalize_path(path);
        match self.nodes.get_mut(&path) {
            Some(node) => {
                if !can_change_metadata(&node.info) {
                    return Err(FsError::PermissionDenied);
                }
                node.info.hidden = hidden;
                Ok(())
            }
            None => Err(FsError::NotFound),
        }
    }

    /// Check if file is hidden
    pub fn is_hidden(&self, path: &str) -> Result<bool, FsError> {
        let path = normalize_path(path);
        match self.nodes.get(&path) {
            Some(node) => Ok(node.info.hidden),
            None => Err(FsError::NotFound),
        }
    }

    /// Lock a file (prevent modifications)
    pub fn lock_file(&mut self, path: &str) -> Result<(), FsError> {
        let path = normalize_path(path);
        match self.nodes.get_mut(&path) {
            Some(node) => {
                if !can_change_metadata(&node.info) {
                    return Err(FsError::PermissionDenied);
                }
                node.info.locked = true;
                Ok(())
            }
            None => Err(FsError::NotFound),
        }
    }

    /// Unlock a file
    pub fn unlock_file(&mut self, path: &str) -> Result<(), FsError> {
        let path = normalize_path(path);
        if self.in_readonly_mount(&path) {
            return Err(FsError::PermissionDenied); // read-only volume stays locked
        }
        match self.nodes.get_mut(&path) {
            Some(node) => {
                if !can_change_metadata(&node.info) {
                    return Err(FsError::PermissionDenied);
                }
                node.info.locked = false;
                Ok(())
            }
            None => Err(FsError::NotFound),
        }
    }

    /// Check if file is locked
    pub fn is_locked(&self, path: &str) -> Result<bool, FsError> {
        let path = normalize_path(path);
        match self.nodes.get(&path) {
            Some(node) => Ok(node.info.locked),
            None => Err(FsError::NotFound),
        }
    }

    /// Add a tag to a file
    pub fn add_tag(&mut self, path: &str, tag: &str) -> Result<(), FsError> {
        let path = normalize_path(path);
        match self.nodes.get_mut(&path) {
            Some(node) => {
                if !can_change_metadata(&node.info) {
                    return Err(FsError::PermissionDenied);
                }
                let tag = String::from(tag);
                if !node.info.tags.contains(&tag) {
                    node.info.tags.push(tag);
                }
                Ok(())
            }
            None => Err(FsError::NotFound),
        }
    }

    /// Remove a tag from a file
    pub fn remove_tag(&mut self, path: &str, tag: &str) -> Result<(), FsError> {
        let path = normalize_path(path);
        match self.nodes.get_mut(&path) {
            Some(node) => {
                if !can_change_metadata(&node.info) {
                    return Err(FsError::PermissionDenied);
                }
                node.info.tags.retain(|t| t != tag);
                Ok(())
            }
            None => Err(FsError::NotFound),
        }
    }

    /// Get all tags for a file
    pub fn get_tags(&self, path: &str) -> Result<Vec<String>, FsError> {
        let path = normalize_path(path);
        match self.nodes.get(&path) {
            Some(node) => Ok(node.info.tags.clone()),
            None => Err(FsError::NotFound),
        }
    }

    /// Set file permissions
    pub fn set_permissions(&mut self, path: &str, perms: Permissions) -> Result<(), FsError> {
        let path = normalize_path(path);
        match self.nodes.get_mut(&path) {
            Some(node) => {
                if !can_change_metadata(&node.info) {
                    return Err(FsError::PermissionDenied);
                }
                node.info.permissions = perms;
                node.info.mode = mode_from_permissions(perms);
                Ok(())
            }
            None => Err(FsError::NotFound),
        }
    }

    /// Set Unix-style mode bits.
    pub fn set_mode(&mut self, path: &str, mode: u16) -> Result<(), FsError> {
        let path = normalize_path(path);
        match self.nodes.get_mut(&path) {
            Some(node) => {
                if !can_change_metadata(&node.info) {
                    return Err(FsError::PermissionDenied);
                }
                node.set_mode(mode);
                Ok(())
            }
            None => Err(FsError::NotFound),
        }
    }

    /// Change file owner. Root only.
    pub fn set_owner(&mut self, path: &str, uid: UserId, gid: GroupId) -> Result<(), FsError> {
        if acting_cred().map_or(true, |c| c.uid != 0) {
            return Err(FsError::PermissionDenied);
        }
        let path = normalize_path(path);
        match self.nodes.get_mut(&path) {
            Some(node) => {
                node.set_owner(uid, gid);
                Ok(())
            }
            None => Err(FsError::NotFound),
        }
    }

    /// Find files by pattern (name contains)
    pub fn find_by_name(&self, pattern: &str) -> Vec<FileInfo> {
        self.nodes.values()
            .filter(|n| n.info.name.contains(pattern))
            .map(|n| n.info.clone())
            .collect()
    }

    /// Find files by extension
    pub fn find_by_extension(&self, ext: &str) -> Vec<FileInfo> {
        let ext = if ext.starts_with('.') { ext.to_string() } else { format!(".{}", ext) };
        self.nodes.values()
            .filter(|n| n.info.file_type == FileType::Regular && n.info.name.ends_with(&ext))
            .map(|n| n.info.clone())
            .collect()
    }

    /// Find files containing text
    pub fn find_by_content(&self, text: &str) -> Vec<FileInfo> {
        let text_bytes = text.as_bytes();
        self.nodes.values()
            .filter(|n| n.info.file_type == FileType::Regular && 
                       n.content.windows(text_bytes.len()).any(|w| w == text_bytes))
            .map(|n| n.info.clone())
            .collect()
    }

    /// Find files by tag
    pub fn find_by_tag(&self, tag: &str) -> Vec<FileInfo> {
        self.nodes.values()
            .filter(|n| n.info.tags.iter().any(|t| t == tag))
            .map(|n| n.info.clone())
            .collect()
    }
}

fn normalize_path(path: &str) -> String {
    // Canonicalize a VFS path: collapse duplicate slashes, drop "." segments,
    // and resolve ".." by popping the previous component.  Resolving ".."
    // here (defense in depth) ensures every public VFS method keys on a single
    // canonical path, so "/a/../b" and "/b" can never become distinct nodes
    // and permission/lock checks can't be bypassed via a non-canonical alias.
    let absolute = path.starts_with('/');

    let mut components: Vec<&str> = Vec::new();
    for part in path.split('/') {
        match part {
            "" | "." => {}
            ".." => {
                // For absolute paths a ".." at the root is clamped to root
                // (cannot escape "/").  For relative paths a leading ".." is
                // preserved so the caller's base is respected.
                match components.last() {
                    Some(&last) if last != ".." => {
                        components.pop();
                    }
                    _ if absolute => {}
                    _ => components.push(".."),
                }
            }
            _ => components.push(part),
        }
    }

    if absolute {
        if components.is_empty() {
            String::from("/")
        } else {
            format!("/{}", components.join("/"))
        }
    } else if components.is_empty() {
        String::from(".")
    } else {
        components.join("/")
    }
}

fn get_parent_path(path: &str) -> String {
    if path == "/" { return String::from("/"); }
    match path.rfind('/') {
        Some(0) => String::from("/"),
        Some(idx) => String::from(&path[..idx]),
        None => String::from("/"),
    }
}

#[derive(Debug, Clone)]
pub enum FsError {
    NotFound,
    AlreadyExists,
    NotAFile,
    NotADirectory,
    DirectoryNotEmpty,
    PermissionDenied,
    IoError,
    AlreadyMounted,
    NotMounted,
    DeviceNotFound,
    DeviceBusy,
}

impl Service for VirtualFilesystem {
    fn start(&mut self) -> Result<(), ServiceError> { self.state = ServiceState::Running; Ok(()) }
    fn stop(&mut self) -> Result<(), ServiceError> { self.state = ServiceState::Stopped; Ok(()) }
    fn state(&self) -> ServiceState { self.state }
    fn handle_message(&mut self, _msg: Message) -> Result<Message, ServiceError> {
        Err(ServiceError::Internal(String::from("Not implemented")))
    }
    fn info(&self) -> ServiceInfo {
        ServiceInfo {
            id: 1,
            name: String::from("vfs"),
            name_ar: String::from("vfs"),
            state: self.state,
            pid: None,
            description: String::from("Virtual Filesystem Service"),
        }
    }
}

// ── Mounted-volume helpers ───────────────────────────────────────────────────

/// Largest single file read into RAM at mount time.
const FAT_FILE_MAX: usize = 16 * 1024 * 1024;
/// Total file bytes one FAT mount may load.
const FAT_MOUNT_BUDGET: usize = 32 * 1024 * 1024;

/// Attributes of a node materialized from a FAT entry: owned by root,
/// read-only (0555 dirs, 0444 files) and `locked` so every write path refuses.
fn fat_node_attrs(node: &mut VfsNode, e: &crate::servers::fat::FatEntry, dir: bool) {
    node.info.owner_uid = 0;
    node.info.owner_gid = 0;
    node.set_mode(if dir { 0o555 } else { 0o444 });
    node.info.locked = true;
    node.info.hidden = e.hidden() || e.name.starts_with('.');
}

/// Mount points of kernel-served volumes (FAT), readable without taking the
/// VFS lock — the syscall layer uses it to keep these paths on the in-kernel
/// VFS even inside trees that are otherwise routed to fsd (`/Volumes`).
static KERNEL_VOLUMES: spin::RwLock<Vec<String>> = spin::RwLock::new(Vec::new());

fn register_kernel_volume(mp: &str) {
    let mut v = KERNEL_VOLUMES.write();
    if !v.iter().any(|m| m == mp) {
        v.push(String::from(mp));
    }
}

fn unregister_kernel_volume(mp: &str) {
    KERNEL_VOLUMES.write().retain(|m| m != mp);
}

/// True if `path` is a kernel-mounted volume or inside one.
pub fn is_kernel_volume_path(path: &str) -> bool {
    KERNEL_VOLUMES.read().iter().any(|m| {
        path == m || (path.starts_with(m.as_str()) && path.as_bytes().get(m.len()) == Some(&b'/'))
    })
}

// ── Advisory file locks (flock semantics) ────────────────────────────────────
//
// BSD-flock-style advisory locks keyed by canonical path, owned per open file
// (pid, fd). A shared lock coexists with other shared locks; an exclusive lock
// needs no other holder. Re-locking by the same owner converts the lock.
// Holders are validated lazily with a caller-supplied liveness check (is that
// fd still open on this path?), so a lock never outlives its descriptor even
// if close() does not call back here; process exit drops every lock of the
// pid (`flock_release_pid`). Advisory only: read/write never consult it.

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FlockOwner {
    pub pid: u64,
    pub fd: i32,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FlockOp {
    Shared,
    Exclusive,
    Unlock,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FlockResult {
    Granted,
    WouldBlock,
}

#[derive(Default)]
struct FlockState {
    exclusive: Option<FlockOwner>,
    shared: Vec<FlockOwner>,
}

static FLOCKS: Mutex<BTreeMap<String, FlockState>> = Mutex::new(BTreeMap::new());

/// Apply a flock operation on `path` for `owner`. `alive` says whether another
/// holder's descriptor is still open on this path (stale holders are dropped).
pub fn flock(path: &str, owner: FlockOwner, op: FlockOp, alive: &dyn Fn(FlockOwner) -> bool) -> FlockResult {
    let path = normalize_path(path);
    let mut table = FLOCKS.lock();
    let st = table.entry(path.clone()).or_default();
    // Drop holders whose descriptor is gone.
    if let Some(x) = st.exclusive {
        if x != owner && !alive(x) {
            st.exclusive = None;
        }
    }
    st.shared.retain(|o| *o == owner || alive(*o));
    // A request first releases the owner's current lock (flock conversion).
    if st.exclusive == Some(owner) {
        st.exclusive = None;
    }
    st.shared.retain(|o| *o != owner);
    let res = match op {
        FlockOp::Unlock => FlockResult::Granted,
        FlockOp::Shared => {
            if st.exclusive.is_some() {
                FlockResult::WouldBlock
            } else {
                st.shared.push(owner);
                FlockResult::Granted
            }
        }
        FlockOp::Exclusive => {
            if st.exclusive.is_some() || !st.shared.is_empty() {
                FlockResult::WouldBlock
            } else {
                st.exclusive = Some(owner);
                FlockResult::Granted
            }
        }
    };
    if st.exclusive.is_none() && st.shared.is_empty() {
        table.remove(&path);
    }
    res
}

/// Drop every lock held by `pid` (process exit).
pub fn flock_release_pid(pid: u64) {
    let mut table = FLOCKS.lock();
    for st in table.values_mut() {
        if st.exclusive.map_or(false, |o| o.pid == pid) {
            st.exclusive = None;
        }
        st.shared.retain(|o| o.pid != pid);
    }
    table.retain(|_, st| st.exclusive.is_some() || !st.shared.is_empty());
}

/// Drop every lock on `prefix` or below it (unmount).
fn flock_drop_prefix(prefix: &str) {
    let sub = format!("{}/", prefix);
    FLOCKS.lock().retain(|p, _| p != prefix && !p.starts_with(&sub));
}

/// Current locks: (path, exclusive holder, shared holders) — diagnostics.
pub fn flock_list() -> Vec<(String, Option<FlockOwner>, Vec<FlockOwner>)> {
    FLOCKS.lock().iter().map(|(p, st)| (p.clone(), st.exclusive, st.shared.clone())).collect()
}

lazy_static! {
    pub static ref VFS: Mutex<VirtualFilesystem> = Mutex::new(VirtualFilesystem::new());
    pub static ref FILESYSTEM: Mutex<VirtualFilesystem> = Mutex::new(VirtualFilesystem::new());
}

#[cfg(feature = "test_mode")]
mod tests {
    use super::normalize_path;

    /// `..` must be resolved, never left literal, so "/a/../b" canonicalizes to
    /// "/b" (prevents ghost nodes / non-canonical permission/lock aliases).
    pub fn normalize_resolves_dotdot() {
        assert_eq!(normalize_path("/a/../b"), "/b");
        assert_eq!(normalize_path("/a/b/../../c"), "/c");
        assert_eq!(normalize_path("/a/./b/"), "/a/b");
    }

    /// `..` at or above root is clamped to "/" — an absolute path can never
    /// escape the filesystem root.
    pub fn normalize_clamps_above_root() {
        assert_eq!(normalize_path("/../../../etc"), "/etc");
        assert_eq!(normalize_path("/.."), "/");
        assert_eq!(normalize_path("/"), "/");
    }

    /// Duplicate and trailing slashes collapse to a single canonical form.
    pub fn normalize_collapses_slashes() {
        assert_eq!(normalize_path("//a///b//"), "/a/b");
        assert_eq!(normalize_path("/a/"), "/a");
    }
}

/// Test registry consumed by `kernel::testing::run_all` under `test_mode`.
#[cfg(feature = "test_mode")]
pub static TESTS: &[crate::kernel::testing::TestCase] = &[
    ("normalize_resolves_dotdot", tests::normalize_resolves_dotdot),
    ("normalize_clamps_above_root", tests::normalize_clamps_above_root),
    ("normalize_collapses_slashes", tests::normalize_collapses_slashes),
];

