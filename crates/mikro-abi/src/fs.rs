//! Filesystem boundary types: `Stat`, `DirEntry`, and file-type codes.

use crate::static_assert_size;

/// File-type codes returned by `stat()`/`readdir()` (mirrors the kernel VFS).
pub const FT_REGULAR: u32 = 1;
pub const FT_DIRECTORY: u32 = 2;
pub const FT_SYMLINK: u32 = 3;
pub const FT_BLOCKDEV: u32 = 4;
pub const FT_CHARDEV: u32 = 5;
pub const FT_MOUNTPOINT: u32 = 6;

/// File metadata written by `stat`/`fstat` (40 bytes on the wire).
///
/// The `mtime`/`atime`/`ctime` fields replaced a single `reserved` word; the
/// in-kernel legacy stub (`src/user/syscall.rs`) used to omit them, which was the
/// 32-vs-40-byte drift this shared crate exists to prevent.
#[repr(C)]
#[derive(Debug, Clone, Copy)]
pub struct Stat {
    pub file_type: u32,
    pub mode: u32,
    pub uid: u32,
    pub gid: u32,
    pub size: u64,
    pub flags: u32,
    /// Modification time (Unix seconds; 0 = unknown).
    pub mtime: u32,
    /// Access time (Unix seconds; 0 = unknown).
    pub atime: u32,
    /// Status-change time (Unix seconds; 0 = unknown).
    pub ctime: u32,
}
static_assert_size!(Stat, 40);

impl Stat {
    pub const fn zeroed() -> Self {
        Stat { file_type: 0, mode: 0, uid: 0, gid: 0, size: 0, flags: 0, mtime: 0, atime: 0, ctime: 0 }
    }
    pub fn is_dir(&self) -> bool {
        self.file_type == FT_DIRECTORY || self.file_type == FT_MOUNTPOINT
    }
}

/// One directory entry returned by `readdir` (160 bytes on the wire).
#[repr(C)]
#[derive(Debug, Clone, Copy)]
pub struct DirEntry {
    pub name: [u8; 128],
    pub file_type: u32, // 1=regular 2=dir 3=symlink 4=block 5=char 6=mount
    pub mode: u32,
    pub uid: u32,
    pub gid: u32,
    pub size: u64,
    pub flags: u32, // bit0 hidden, bit1 locked
    pub reserved: u32,
}
static_assert_size!(DirEntry, 160);

impl DirEntry {
    pub const fn zeroed() -> Self {
        DirEntry { name: [0; 128], file_type: 0, mode: 0, uid: 0, gid: 0, size: 0, flags: 0, reserved: 0 }
    }
    /// The NUL-terminated name as a byte slice.
    pub fn name_bytes(&self) -> &[u8] {
        let len = self.name.iter().position(|&b| b == 0).unwrap_or(self.name.len());
        &self.name[..len]
    }
    /// The NUL-terminated name as a `&str` (empty on invalid UTF-8).
    pub fn name_str(&self) -> &str {
        core::str::from_utf8(self.name_bytes()).unwrap_or("")
    }
    pub fn is_dir(&self) -> bool {
        self.file_type == FT_DIRECTORY || self.file_type == FT_MOUNTPOINT
    }
}

/// Filesystem capacity report written by `statfs` (40 bytes on the wire).
///
/// Describes the persistent MikroFS disk: `total_bytes` is the whole disk
/// (ATA IDENTIFY capacity), `used_bytes` the sector-rounded file data plus the
/// fixed reserved areas (boot/metadata/journal region below the data start and
/// the fsd partition), `free_bytes` the rest. `files` counts used MikroFS
/// table entries (files + directories). All zero when no disk is present.
#[repr(C)]
#[derive(Debug, Clone, Copy)]
pub struct StatFs {
    pub total_bytes: u64,
    pub used_bytes: u64,
    pub free_bytes: u64,
    /// Bytes of `used_bytes` that are reserved areas rather than file data.
    pub reserved_bytes: u64,
    pub files: u32,
    pub block_size: u32,
}
static_assert_size!(StatFs, 40);

impl StatFs {
    pub const fn zeroed() -> Self {
        StatFs { total_bytes: 0, used_bytes: 0, free_bytes: 0, reserved_bytes: 0, files: 0, block_size: 0 }
    }
}
