//! Mount Manager
//!
//! Tracks all mounted filesystems and provides the authoritative mount
//! table used by the VFS layer.  Also handles bind-mounts, pivot_root and
//! lazy unmount logic.

use alloc::string::String;
use alloc::vec::Vec;
use spin::Mutex;
use lazy_static::lazy_static;

// ============================================================
// Filesystem type registry
// ============================================================

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FsType {
    Mikro,      // native MikroFS
    TmpFs,      // RAM-backed tmpfs
    DevFs,      // /dev  – device nodes
    ProcFs,     // /proc – process info
    SysFs,      // /sys  – driver/device info
    Bind,       // bind-mount of another path
    Fat,        // FAT12/16/32 (read-only, servers::fat)
    Unknown(String),
}

impl FsType {
    pub fn from_str(s: &str) -> Self {
        match s {
            "mikro" | "mikrofs" => FsType::Mikro,
            "tmpfs" | "tmp"    => FsType::TmpFs,
            "devfs" | "dev"    => FsType::DevFs,
            "procfs"| "proc"   => FsType::ProcFs,
            "sysfs" | "sys"    => FsType::SysFs,
            "bind"             => FsType::Bind,
            "fat" | "vfat" | "msdos" | "fat12" | "fat16" | "fat32" => FsType::Fat,
            other => FsType::Unknown(String::from(other)),
        }
    }

    pub fn as_str(&self) -> &str {
        match self {
            FsType::Mikro       => "mikro",
            FsType::TmpFs       => "tmpfs",
            FsType::DevFs       => "devfs",
            FsType::ProcFs      => "procfs",
            FsType::SysFs       => "sysfs",
            FsType::Bind        => "bind",
            FsType::Fat         => "fat",
            FsType::Unknown(s)  => s.as_str(),
        }
    }
}

// ============================================================
// Mount flags
// ============================================================

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct MountFlags(pub u32);

impl MountFlags {
    pub const READ_ONLY:    MountFlags = MountFlags(1 << 0);
    pub const NO_EXEC:      MountFlags = MountFlags(1 << 1);
    pub const NO_SUID:      MountFlags = MountFlags(1 << 2);
    pub const NO_DEV:       MountFlags = MountFlags(1 << 3);
    pub const NO_ATIME:     MountFlags = MountFlags(1 << 4);
    pub const BIND:         MountFlags = MountFlags(1 << 5);
    pub const REC:          MountFlags = MountFlags(1 << 6);
    pub const LAZY_UMOUNT:  MountFlags = MountFlags(1 << 7);

    pub fn empty() -> Self { MountFlags(0) }

    pub fn contains(self, other: MountFlags) -> bool {
        self.0 & other.0 == other.0
    }
}

impl core::ops::BitOr for MountFlags {
    type Output = Self;
    fn bitor(self, rhs: Self) -> Self { MountFlags(self.0 | rhs.0) }
}

impl core::ops::BitOrAssign for MountFlags {
    fn bitor_assign(&mut self, rhs: Self) { self.0 |= rhs.0; }
}

// ============================================================
// Mount entry
// ============================================================

#[derive(Debug, Clone)]
pub struct MountEntry {
    pub id:          u32,
    pub device:      String,       // e.g. "/dev/hda", "tmpfs", "none"
    pub mount_point: String,       // e.g. "/", "/tmp", "/dev"
    pub fs_type:     FsType,
    pub flags:       MountFlags,
    /// Total bytes (0 if unknown)
    pub total_size:  u64,
    /// Used bytes
    pub used_size:   u64,
    /// Reference count (open files, child mounts)
    pub ref_count:   u32,
}

impl MountEntry {
    pub fn is_readonly(&self) -> bool {
        self.flags.contains(MountFlags::READ_ONLY)
    }
}

// ============================================================
// Mount manager
// ============================================================

pub struct MountManager {
    entries: Vec<MountEntry>,
    next_id: u32,
}

impl MountManager {
    fn new() -> Self {
        MountManager { entries: Vec::new(), next_id: 1 }
    }

    /// Mount a filesystem
    pub fn mount(
        &mut self,
        device: &str,
        mount_point: &str,
        fs_type: &str,
        flags: MountFlags,
        total_size: u64,
    ) -> Result<u32, &'static str> {
        // Reject duplicate mount points
        if self.entries.iter().any(|e| e.mount_point == mount_point) {
            return Err("mount point already in use");
        }

        let id = self.next_id;
        self.next_id += 1;

        self.entries.push(MountEntry {
            id,
            device:      String::from(device),
            mount_point: String::from(mount_point),
            fs_type:     FsType::from_str(fs_type),
            flags,
            total_size,
            used_size:   0,
            ref_count:   0,
        });

        crate::serial_println!("[mount] {} on {} type {}", device, mount_point, fs_type);
        Ok(id)
    }

    /// Unmount by mount point
    pub fn umount(&mut self, mount_point: &str, lazy: bool) -> Result<(), &'static str> {
        let pos = self.entries.iter().position(|e| e.mount_point == mount_point)
            .ok_or("not mounted")?;

        let entry = &self.entries[pos];
        if entry.ref_count > 0 && !lazy {
            return Err("device is busy");
        }
        if lazy {
            // Just mark as lazy-unmounted; actually removed when ref_count → 0
            self.entries[pos].flags |= MountFlags::LAZY_UMOUNT;
            return Ok(());
        }

        let mp = self.entries[pos].mount_point.clone();
        self.entries.remove(pos);
        crate::serial_println!("[mount] Unmounted {}", mp);
        Ok(())
    }

    /// Resolve which mount entry owns `path` (longest prefix match)
    pub fn resolve(&self, path: &str) -> Option<&MountEntry> {
        let mut best: Option<&MountEntry> = None;
        let mut best_len = 0;
        for e in &self.entries {
            if under(path, &e.mount_point) {
                let len = e.mount_point.len();
                if len > best_len {
                    best_len = len;
                    best = Some(e);
                }
            }
        }
        best
    }

    /// Increment ref count for the mount containing `path`
    pub fn inc_ref(&mut self, path: &str) {
        if let Some(pos) = self.entries.iter().position(|e| path.starts_with(e.mount_point.as_str())) {
            self.entries[pos].ref_count += 1;
        }
    }

    /// Decrement ref count; auto-remove lazy-unmounted entries at 0
    pub fn dec_ref(&mut self, path: &str) {
        if let Some(pos) = self.entries.iter().position(|e| path.starts_with(e.mount_point.as_str())) {
            let rc = &mut self.entries[pos].ref_count;
            if *rc > 0 { *rc -= 1; }
            if *rc == 0 && self.entries[pos].flags.contains(MountFlags::LAZY_UMOUNT) {
                let mp = self.entries[pos].mount_point.clone();
                self.entries.remove(pos);
                crate::serial_println!("[mount] Lazy unmount complete: {}", mp);
            }
        }
    }

    pub fn list(&self) -> &[MountEntry] {
        &self.entries
    }

    pub fn get_by_id(&self, id: u32) -> Option<&MountEntry> {
        self.entries.iter().find(|e| e.id == id)
    }
}

/// `path` is `mp` itself or inside it (component boundary, so `/mnt/a` does
/// not own `/mnt/ab`).
fn under(path: &str, mp: &str) -> bool {
    mp == "/" || path == mp || (path.starts_with(mp) && path.as_bytes().get(mp.len()) == Some(&b'/'))
}

lazy_static! {
    pub static ref MOUNT_MANAGER: Mutex<MountManager> = Mutex::new(MountManager::new());
}

// ============================================================
// Initialisation (populate with well-known pseudo-filesystems)
// ============================================================

pub fn init() {
    let mut mm = MOUNT_MANAGER.lock();

    // Persistent MikroFS volume (the IDE disk, `ata0` in the block layer) backs
    // the whole root filesystem.
    let disk_bytes = crate::drivers::ata::get_sectors() * 512;
    let _ = mm.mount("/dev/ata0", "/", "mikro", MountFlags::empty(), disk_bytes);
    // Device filesystem
    let _ = mm.mount("devfs",    "/dev", "devfs", MountFlags::NO_EXEC | MountFlags::NO_SUID, 0);
    // Proc filesystem
    let _ = mm.mount("procfs", "/proc", "procfs", MountFlags::READ_ONLY, 0);

    crate::serial_println!("[mount] Mount table initialised ({} entries)", mm.entries.len());
}

// ============================================================
// Convenience wrappers
// ============================================================

pub fn mount(device: &str, mount_point: &str, fs_type: &str, flags: MountFlags, size: u64)
    -> Result<u32, &'static str>
{
    MOUNT_MANAGER.lock().mount(device, mount_point, fs_type, flags, size)
}

pub fn umount(mount_point: &str) -> Result<(), &'static str> {
    MOUNT_MANAGER.lock().umount(mount_point, false)
}

pub fn list() -> Vec<MountEntry> {
    MOUNT_MANAGER.lock().entries.clone()
}
