//! Disk Utility syscalls (340-349): disk / partition / volume listing with
//! filesystem, label, mount point and usage; mounting and unmounting FAT
//! volumes; erasing a device as a fresh FAT16/FAT32 volume (an incremental
//! job, so the caller can show progress and the system never stalls on a
//! long synchronous write); writing a new GPT; and the usage of the fsd Data
//! store.
//!
//! ## Safety model (data loss is the worst bug here)
//! * `format`, `partition` and `unmount` are admin-only (same rule as the
//!   account syscalls: root, an Admin-role process, or the compositor while an
//!   Admin is logged in). `mount` (read-only) is open to the logged-in
//!   session's user too.
//! * The system disk — the persistence disk holding MikroFS, its journal and
//!   the fsd Data store — and anything on it are never erased or
//!   re-partitioned (EACCES), whatever the caller's privilege.
//! * A device that is mounted, or whose parent / child partition is mounted,
//!   or that is part of a running job, is refused (EBUSY). Unmount is refused
//!   while any process has a file open or its working directory inside.
//! * Labels / names / sizes are validated; formatting writes the boot sector
//!   last (an interrupted format never looks like a valid volume) and
//!   partitioning clears the old table first.

use alloc::collections::BTreeMap;
use alloc::format;
use alloc::string::String;
use alloc::sync::Arc;
use alloc::vec::Vec;
use spin::Mutex;

use mikro_abi::{
    DiskEntry, DiskJobInfo, DISK_BUS_IDE, DISK_BUS_NVME, DISK_BUS_SATA, DISK_BUS_UNKNOWN, DISK_BUS_VIRTIO,
    DISK_FS_FAT12, DISK_FS_FAT16, DISK_FS_FAT32, DISK_FS_FSD2, DISK_FS_MIKROFS, DISK_FS_NONE, DISK_FS_UNKNOWN,
    DISK_F_BUSY, DISK_F_CALLER_ADMIN, DISK_F_HAS_PARTS, DISK_F_MOUNTABLE, DISK_F_MOUNTED, DISK_F_READ_ONLY,
    DISK_F_SYSTEM, DISK_F_USAGE, DISK_JOB_DONE, DISK_JOB_NONE, DISK_JOB_RUNNING, DISK_KIND_DISK,
    DISK_KIND_PARTITION, DISK_KIND_VOLUME, DISK_SCHEME_GPT, DISK_SCHEME_MBR, DISK_SCHEME_NONE,
};

use crate::drivers::blockdev::{self, BlockDevice, DevKind, SECTOR_SIZE};
use crate::drivers::gpt;
use crate::kernel::scheduler::ProcessId;
use crate::kernel::security::{has_capability, Capability, SECURITY};
use crate::kernel::users::{self, Privilege, USER_MANAGER};
use crate::servers::fat::{self, FatVolume};
use crate::servers::filesystem::{self as vfs, FILESYSTEM};

use super::abi::{SyscallError, SyscallResult};
use super::copy::{copy_c_string_from_user, copy_from_user, copy_object_to_user, copy_to_user};
use super::fd::FD_TABLES;
use super::path::PROCESS_CWDS;
use super::fill_fixed;

const MAX_RECORDS: usize = 64;
/// Sectors written per `disk_job` step (128 KiB): bounded work per call.
const JOB_STEP_SECTORS: u64 = 256;
/// Largest FAT counted for free space in one listing (2 MiB of FAT).
const MAX_FAT_SCAN: u64 = 4096;

// ── Who is calling ──────────────────────────────────────────────────────────

/// `(acting uid, is_admin)` — the account-syscall rule (see `accounts.rs`).
fn caller_identity(pid: ProcessId) -> Option<(u32, bool)> {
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

fn is_admin(pid: ProcessId) -> bool {
    matches!(caller_identity(pid), Some((_, true)))
}

fn require_admin(pid: ProcessId, what: &str) -> Result<(), SyscallError> {
    if is_admin(pid) {
        return Ok(());
    }
    crate::serial_println!("[disks] pid={} denied {}: not an administrator", pid, what);
    audit(pid, false, format!("disk {} denied: not an administrator", what));
    Err(SyscallError::EPERM)
}

fn audit(pid: ProcessId, success: bool, details: String) {
    use crate::kernel::security::AuditEventType;
    let uid = caller_identity(pid).map_or(u32::MAX, |c| c.0);
    let kind = if success { AuditEventType::CapabilityUse } else { AuditEventType::PermissionDenied };
    SECURITY.write().record_event(pid, uid, kind, success, details);
}

/// Mounting (read-only): an admin, or a process of the logged-in session.
fn require_session(pid: ProcessId) -> Result<(), SyscallError> {
    if is_admin(pid) {
        return Ok(());
    }
    let session = users::authenticated_identity().map(|s| s.0);
    let me = caller_identity(pid).map(|c| c.0);
    if session.is_some() && session == me {
        Ok(())
    } else {
        Err(SyscallError::EPERM)
    }
}

fn process_alive(pid: ProcessId) -> bool {
    use crate::kernel::process::{ProcessState, PROCESS_MANAGER};
    PROCESS_MANAGER.lock().get_process(pid).map_or(false, |p| p.state != ProcessState::Terminated)
}

// ── Device facts ────────────────────────────────────────────────────────────

fn system_disk_name() -> Option<String> {
    blockdev::system_disk().map(|d| String::from(d.name()))
}

/// The system disk, or a partition of it. The IDE PIO disk (`ata*`) is the
/// persistence disk by construction, so it counts even if not designated.
fn is_system(dev: &Arc<dyn BlockDevice>) -> bool {
    let sys = system_disk_name();
    let disk = dev.partition_info().map(|p| p.0).unwrap_or_else(|| String::from(dev.name()));
    disk.starts_with("ata") || sys.as_deref() == Some(disk.as_str())
}

fn bus_of(name: &str) -> u32 {
    if name.starts_with("ata") {
        DISK_BUS_IDE
    } else if name.starts_with("sata") {
        DISK_BUS_SATA
    } else if name.starts_with("nvme") {
        DISK_BUS_NVME
    } else if name.starts_with("vd") {
        DISK_BUS_VIRTIO
    } else {
        DISK_BUS_UNKNOWN
    }
}

/// `(device path, mount point)` of every VFS mount.
fn mounts() -> Vec<(String, String)> {
    let fs = FILESYSTEM.lock();
    fs.list_mounts().iter().map(|m| (m.device.clone(), m.mount_point.clone())).collect()
}

fn mount_of(mounts: &[(String, String)], name: &str) -> Option<String> {
    let path = format!("/dev/{}", name);
    mounts.iter().find(|(d, _)| *d == path).map(|(_, mp)| mp.clone())
}

fn children_of(devs: &[Arc<dyn BlockDevice>], disk: &str) -> Vec<Arc<dyn BlockDevice>> {
    devs.iter().filter(|d| d.partition_info().map_or(false, |p| p.0 == disk)).cloned().collect()
}

/// Is `dev`, its parent disk or any of its partitions mounted?
fn mounted_family(devs: &[Arc<dyn BlockDevice>], mounts: &[(String, String)], dev: &Arc<dyn BlockDevice>) -> bool {
    if mount_of(mounts, dev.name()).is_some() {
        return true;
    }
    match dev.partition_info() {
        Some((parent, _, _)) => mount_of(mounts, &parent).is_some(),
        None => children_of(devs, dev.name()).iter().any(|c| mount_of(mounts, c.name()).is_some()),
    }
}

// ── Filesystem probe cache ──────────────────────────────────────────────────

#[derive(Clone)]
struct Probe {
    fs: u32,
    label: String,
    total: u64,
    free: Option<u64>,
    scheme: u32,
}

static PROBES: Mutex<BTreeMap<String, Probe>> = Mutex::new(BTreeMap::new());

/// Forget cached facts of `name` and every device whose name starts with it
/// (a disk and its partitions).
fn invalidate(name: &str) {
    PROBES.lock().retain(|k, _| !same_family(k, name));
}

fn probe(dev: &Arc<dyn BlockDevice>, has_parts: bool) -> Probe {
    if let Some(p) = PROBES.lock().get(dev.name()) {
        return p.clone();
    }
    let mut p = Probe { fs: DISK_FS_NONE, label: String::new(), total: 0, free: None, scheme: DISK_SCHEME_NONE };
    if dev.kind() == DevKind::Disk {
        p.scheme = match gpt::scheme(dev) {
            gpt::Scheme::Gpt => DISK_SCHEME_GPT,
            gpt::Scheme::Mbr => DISK_SCHEME_MBR,
            gpt::Scheme::None => DISK_SCHEME_NONE,
        };
    }
    if !has_parts {
        if let Some(vol) = FatVolume::open(dev.clone()) {
            p.fs = match vol.fat_bits() {
                12 => DISK_FS_FAT12,
                16 => DISK_FS_FAT16,
                _ => DISK_FS_FAT32,
            };
            p.label = String::from(vol.label());
            let cb = vol.cluster_bytes() as u64;
            p.total = vol.cluster_count() as u64 * cb;
            p.free = vol.free_clusters(MAX_FAT_SCAN).map(|f| f as u64 * cb);
        } else if !is_blank(dev) {
            p.fs = DISK_FS_UNKNOWN;
        }
    }
    PROBES.lock().insert(String::from(dev.name()), p.clone());
    p
}

/// First sector all zero (nothing recognisable on it).
fn is_blank(dev: &Arc<dyn BlockDevice>) -> bool {
    let mut b = [0u8; SECTOR_SIZE];
    dev.read_sectors(0, 1, &mut b).map_or(false, |_| b.iter().all(|&x| x == 0))
}

// ── Format job ──────────────────────────────────────────────────────────────

struct Job {
    owner: ProcessId,
    dev: Arc<dyn BlockDevice>,
    plan: fat::FormatPlan,
    label: String,
    /// Index into `plan.zero` and the offset inside that range.
    zi: usize,
    zoff: u64,
    done: u64,
    total: u64,
    finished: bool,
    error: i64,
}

static JOB: Mutex<Option<Job>> = Mutex::new(None);

/// Name of the device a live (unfinished, owner alive) job writes, if any.
fn busy_device() -> Option<String> {
    let j = JOB.lock();
    let j = j.as_ref()?;
    if j.finished || !process_alive(j.owner) {
        return None;
    }
    Some(String::from(j.dev.name()))
}

/// Is `name` the job's device, its parent disk or one of its partitions?
fn involved(name: &str, busy: &Option<String>) -> bool {
    match busy {
        Some(b) => same_family(name, b),
        None => false,
    }
}

/// `a` and `b` are the same device, or a disk and one of its partitions
/// (`<disk>p<n>`).
fn same_family(a: &str, b: &str) -> bool {
    let child = |p: &str, d: &str| p.strip_prefix(d).map_or(false, |r| r.starts_with('p') && r[1..].bytes().all(|c| c.is_ascii_digit()));
    a == b || child(a, b) || child(b, a)
}

/// The checks every destructive operation shares. Returns the device.
fn check_destructive(pid: ProcessId, name: &str, what: &str) -> Result<Arc<dyn BlockDevice>, SyscallError> {
    require_admin(pid, what)?;
    let dev = blockdev::find(name).ok_or(SyscallError::ENXIO)?;
    if is_system(&dev) {
        crate::serial_println!("[disks] pid={} refused {} of {}: system disk", pid, what, name);
        audit(pid, false, format!("disk {} of {} refused: system disk", what, name));
        return Err(SyscallError::EACCES);
    }
    if dev.read_only() || dev.sector_size() as usize != SECTOR_SIZE {
        return Err(SyscallError::EACCES);
    }
    let devs = blockdev::devices();
    if mounted_family(&devs, &mounts(), &dev) {
        return Err(SyscallError::EBUSY);
    }
    if involved(dev.name(), &busy_device()) {
        return Err(SyscallError::EBUSY);
    }
    Ok(dev)
}

/// `disk_format(dev_ptr, label_ptr, fs)` — validate and start a format job.
pub(super) fn sys_disk_format(pid: ProcessId, dev_ptr: u64, label_ptr: u64, fs: u64) -> SyscallResult {
    let name = copy_c_string_from_user(pid, dev_ptr, 32)?;
    let label = if label_ptr == 0 { String::new() } else { copy_c_string_from_user(pid, label_ptr, 32)? };
    let dev = check_destructive(pid, &name, "format")?;
    let clean = fat::clean_label(&label).ok_or(SyscallError::EINVAL)?;
    let bits = match fs as u32 {
        0 => 0,
        DISK_FS_FAT16 => 16,
        DISK_FS_FAT32 => 32,
        _ => return Err(SyscallError::EINVAL),
    };
    let hidden = dev.partition_info().map_or(0, |p| p.1.min(u32::MAX as u64) as u32);
    let mut serial = [0u8; 4];
    crate::kernel::rng::fill(&mut serial);
    let plan = fat::format_plan(dev.sector_count(), bits, &clean, u32::from_le_bytes(serial), hidden).map_err(|e| {
        crate::serial_println!("[disks] format {}: {}", name, e);
        SyscallError::EINVAL
    })?;
    let total = plan.zero.iter().map(|z| z.1).sum::<u64>() + plan.meta.len() as u64;
    {
        let mut j = JOB.lock();
        if let Some(cur) = j.as_ref() {
            if !cur.finished && process_alive(cur.owner) {
                return Err(SyscallError::EBUSY);
            }
        }
        // Erasing a whole disk destroys its partition table: forget the
        // partitions now so nothing can mount them while the job runs.
        if dev.kind() == DevKind::Disk {
            let gone = blockdev::remove_partitions_of(dev.name());
            if !gone.is_empty() {
                crate::serial_println!("[disks] {}: dropped partitions {:?}", name, gone);
            }
        }
        invalidate(dev.name());
        crate::serial_println!(
            "[disks] pid={} formatting {} as FAT{} \"{}\" ({} clusters of {} B)",
            pid, name, plan.layout.bits, label.trim(), plan.layout.clusters, plan.layout.spc as usize * SECTOR_SIZE
        );
        *j = Some(Job { owner: pid, dev, plan, label: String::from(label.trim()), zi: 0, zoff: 0, done: 0, total, finished: false, error: 0 });
    }
    audit(pid, true, format!("disk format {} started", name));
    Ok(0)
}

/// One bounded step of a job. Returns true when it has finished.
fn step(j: &mut Job) -> Result<bool, SyscallError> {
    let mut budget = JOB_STEP_SECTORS;
    let zeros = alloc::vec![0u8; JOB_STEP_SECTORS as usize * SECTOR_SIZE];
    while budget > 0 && j.zi < j.plan.zero.len() {
        let (lba, count) = j.plan.zero[j.zi];
        let n = (count - j.zoff).min(budget);
        if n > 0 {
            j.dev
                .write_sectors(lba + j.zoff, n as usize, &zeros[..n as usize * SECTOR_SIZE])
                .map_err(|_| SyscallError::EIO)?;
        }
        j.zoff += n;
        j.done += n;
        budget -= n;
        if j.zoff >= count {
            j.zi += 1;
            j.zoff = 0;
        }
    }
    if j.zi < j.plan.zero.len() {
        return Ok(false);
    }
    // Metadata: a handful of sectors, boot sector last.
    j.dev.flush().map_err(|_| SyscallError::EIO)?;
    for (lba, sec) in j.plan.meta.iter() {
        j.dev.write_sectors(*lba, 1, &sec[..]).map_err(|_| SyscallError::EIO)?;
        j.done += 1;
    }
    j.dev.flush().map_err(|_| SyscallError::EIO)?;
    Ok(true)
}

/// `disk_job(out_ptr)` → DISK_JOB_NONE / RUNNING / DONE (once).
pub(super) fn sys_disk_job(pid: ProcessId, out_ptr: u64) -> SyscallResult {
    let mut guard = JOB.lock();
    let Some(j) = guard.as_mut().filter(|j| j.owner == pid) else {
        return Ok(DISK_JOB_NONE);
    };
    if !j.finished {
        match step(j) {
            Ok(true) => {
                j.finished = true;
                let l = j.plan.layout;
                let cb = l.spc as u64 * SECTOR_SIZE as u64;
                let fs = if l.bits == 32 { DISK_FS_FAT32 } else { DISK_FS_FAT16 };
                let free = (l.clusters as u64 - if l.bits == 32 { 1 } else { 0 }) * cb;
                PROBES.lock().insert(
                    String::from(j.dev.name()),
                    Probe { fs, label: j.label.clone(), total: l.clusters as u64 * cb, free: Some(free), scheme: DISK_SCHEME_NONE },
                );
                crate::serial_println!("[disks] format of {} complete", j.dev.name());
            }
            Ok(false) => {}
            Err(e) => {
                j.finished = true;
                j.error = e as i64;
                invalidate(j.dev.name());
                crate::serial_println!("[disks] format of {} failed: write error", j.dev.name());
            }
        }
    }
    let mut info = DiskJobInfo::zeroed();
    info.done_sectors = j.done.min(j.total);
    info.total_sectors = j.total;
    info.error = j.error;
    fill_fixed(&mut info.device, j.dev.name().as_bytes());
    let finished = j.finished;
    if finished {
        *guard = None;
    }
    drop(guard);
    if out_ptr != 0 {
        copy_object_to_user(pid, out_ptr, &info)?;
    }
    Ok(if finished { DISK_JOB_DONE } else { DISK_JOB_RUNNING })
}

/// `disk_partition(dev_ptr, count, names_ptr)` → number of partitions.
pub(super) fn sys_disk_partition(pid: ProcessId, dev_ptr: u64, count: u64, names_ptr: u64) -> SyscallResult {
    let name = copy_c_string_from_user(pid, dev_ptr, 32)?;
    let dev = check_destructive(pid, &name, "partition")?;
    if dev.kind() != DevKind::Disk || !(1..=4).contains(&count) {
        return Err(SyscallError::EINVAL);
    }
    let mut names: Vec<String> = Vec::new();
    if names_ptr != 0 {
        let raw = copy_from_user(pid, names_ptr, 4 * 40, 4 * 40)?;
        for part in raw.split(|&b| b == 0).take(count as usize) {
            let s = core::str::from_utf8(part).map_err(|_| SyscallError::EINVAL)?;
            if s.chars().count() > 36 || s.chars().any(|c| c.is_control()) {
                return Err(SyscallError::EINVAL);
            }
            names.push(String::from(s));
        }
    }
    let layout = gpt::equal_layout(dev.sector_count(), count as usize).ok_or(SyscallError::EINVAL)?;
    let parts: Vec<(u64, u64, String)> =
        layout.iter().enumerate().map(|(i, &(s, e))| (s, e, names.get(i).cloned().unwrap_or_default())).collect();
    {
        // Hold the job lock: no format can start on this disk meanwhile.
        let j = JOB.lock();
        if j.as_ref().map_or(false, |j| !j.finished && process_alive(j.owner) && involved(dev.name(), &Some(String::from(j.dev.name())))) {
            return Err(SyscallError::EBUSY);
        }
        blockdev::remove_partitions_of(dev.name());
        invalidate(dev.name());
        let r = gpt::write_gpt(&dev, &parts);
        let found = blockdev::rescan_disk(dev.name());
        invalidate(dev.name());
        if let Err(e) = r {
            crate::serial_println!("[disks] partition {}: {}", name, e);
            return Err(SyscallError::EIO);
        }
        crate::serial_println!("[disks] pid={} partitioned {}: {:?}", pid, name, found);
    }
    audit(pid, true, format!("disk partition {} ({} partitions)", name, count));
    Ok(count as i64)
}

// ── Mount / unmount ─────────────────────────────────────────────────────────

/// `disk_mount(dev_ptr)` — FAT, read-only, at /Volumes/<label>.
pub(super) fn sys_disk_mount(pid: ProcessId, dev_ptr: u64) -> SyscallResult {
    require_session(pid)?;
    let name = copy_c_string_from_user(pid, dev_ptr, 32)?;
    let dev = blockdev::find(&name).ok_or(SyscallError::ENXIO)?;
    if is_system(&dev) || involved(dev.name(), &busy_device()) {
        return Err(SyscallError::EBUSY);
    }
    let devs = blockdev::devices();
    if mounted_family(&devs, &mounts(), &dev) {
        return Err(SyscallError::EBUSY);
    }
    if dev.kind() == DevKind::Disk && !children_of(&devs, dev.name()).is_empty() {
        return Err(SyscallError::EINVAL); // mount its partitions instead
    }
    let r = FILESYSTEM.lock().mount(dev.name(), "", "auto", true);
    let r = match r {
        // Another volume already uses the label: fall back to the device name.
        Err(vfs::FsError::AlreadyMounted) | Err(vfs::FsError::DirectoryNotEmpty) | Err(vfs::FsError::NotADirectory) => {
            FILESYSTEM.lock().mount(dev.name(), &format!("/Volumes/{}", dev.name()), "auto", true)
        }
        other => other,
    };
    r.map_err(super::fs_error_to_syscall)?;
    invalidate(dev.name());
    Ok(0)
}

/// Does any live process have a file open, or its cwd, at/under `mp`?
fn in_use(mp: &str) -> bool {
    let under = |p: &str| p == mp || (p.starts_with(mp) && p.as_bytes().get(mp.len()) == Some(&b'/'));
    let pids: Vec<ProcessId> = {
        let tables = FD_TABLES.lock();
        tables
            .iter()
            .filter(|(_, t)| t.fds.iter().flatten().any(|d| d.as_file().map_or(false, |f| under(&f.path))))
            .map(|(p, _)| *p)
            .collect()
    };
    if pids.into_iter().any(process_alive) {
        return true;
    }
    let cwd_pids: Vec<ProcessId> = PROCESS_CWDS.lock().iter().filter(|(_, c)| under(c)).map(|(p, _)| *p).collect();
    cwd_pids.into_iter().any(process_alive)
}

/// `disk_unmount(dev_ptr)`.
pub(super) fn sys_disk_unmount(pid: ProcessId, dev_ptr: u64) -> SyscallResult {
    require_admin(pid, "unmount")?;
    let name = copy_c_string_from_user(pid, dev_ptr, 32)?;
    let dev = blockdev::find(&name).ok_or(SyscallError::ENXIO)?;
    let mp = mount_of(&mounts(), dev.name()).ok_or(SyscallError::EINVAL)?;
    // Only volumes mounted onto the VFS by a volume mount — never `/`, the
    // system disk or an fsd tree.
    if is_system(&dev) || mp == "/" || !vfs::is_kernel_volume_path(&mp) {
        return Err(SyscallError::EACCES);
    }
    if in_use(&mp) {
        return Err(SyscallError::EBUSY);
    }
    FILESYSTEM.lock().unmount(&mp).map_err(super::fs_error_to_syscall)?;
    invalidate(dev.name());
    audit(pid, true, format!("disk unmount {} ({})", name, mp));
    Ok(0)
}

// ── Listing ─────────────────────────────────────────────────────────────────

fn rec_bytes(r: &DiskEntry) -> &[u8] {
    // SAFETY: DiskEntry is repr(C) plain data.
    unsafe { core::slice::from_raw_parts(r as *const DiskEntry as *const u8, core::mem::size_of::<DiskEntry>()) }
}

/// The system disk's two filesystems (MikroFS root, fsd Data store).
fn system_volumes(disk: &Arc<dyn BlockDevice>, flags: u32) -> [DiskEntry; 2] {
    const SECTOR: u64 = SECTOR_SIZE as u64;
    let total = disk.sector_count();
    let (lo, hi) = crate::drivers::ata::fsd_partition();
    let fsd_secs = hi.saturating_sub(lo).min(total);

    let mut root = DiskEntry::zeroed();
    fill_fixed(&mut root.name, format!("{}:system", disk.name()).as_bytes());
    fill_fixed(&mut root.parent, disk.name().as_bytes());
    fill_fixed(&mut root.model, b"MikroOS");
    fill_fixed(&mut root.label, b"MikroOS");
    fill_fixed(&mut root.type_name, b"MikroFS");
    fill_fixed(&mut root.mounted_on, b"/");
    root.kind = DISK_KIND_VOLUME;
    root.fs = DISK_FS_MIKROFS;
    root.bus = bus_of(disk.name());
    root.sector_size = SECTOR_SIZE as u32;
    root.sectors = total - fsd_secs;
    root.flags = flags | DISK_F_SYSTEM | DISK_F_MOUNTED | DISK_F_USAGE;
    let entries = crate::servers::mikrofs::list_entries_with_attrs();
    let data: u64 = entries.iter().filter(|e| !e.is_dir).map(|e| (e.size + SECTOR - 1) / SECTOR * SECTOR).sum();
    let meta = crate::servers::mikrofs::reserved_sectors() * SECTOR;
    root.total_bytes = root.sectors * SECTOR;
    root.used_bytes = (data + meta).min(root.total_bytes);
    root.free_bytes = root.total_bytes - root.used_bytes;

    let mut d = DiskEntry::zeroed();
    fill_fixed(&mut d.name, format!("{}:data", disk.name()).as_bytes());
    fill_fixed(&mut d.parent, disk.name().as_bytes());
    fill_fixed(&mut d.model, b"MikroOS Data");
    fill_fixed(&mut d.label, b"Data");
    fill_fixed(&mut d.type_name, b"FSD2");
    if super::fs::fsd_serves("/Users") {
        fill_fixed(&mut d.mounted_on, b"/Users");
        d.flags |= DISK_F_MOUNTED;
    }
    d.kind = DISK_KIND_VOLUME;
    d.fs = DISK_FS_FSD2;
    d.bus = root.bus;
    d.sector_size = SECTOR_SIZE as u32;
    d.start_lba = lo;
    d.sectors = fsd_secs;
    d.flags |= flags | DISK_F_SYSTEM;
    [root, d]
}

/// `disk_list(buf, max)` → records written (or, buf 0, how many exist).
pub(super) fn sys_disk_list(pid: ProcessId, buf: u64, max: u64) -> SyscallResult {
    let devs = blockdev::devices();
    let mounts = mounts();
    let busy = busy_device();
    let admin = if is_admin(pid) { DISK_F_CALLER_ADMIN } else { 0 };
    let sys_name = system_disk_name();
    let mut out: Vec<DiskEntry> = Vec::new();
    for disk in devs.iter().filter(|d| d.kind() == DevKind::Disk) {
        let kids = children_of(&devs, disk.name());
        let system = is_system(disk);
        let mut ordered: Vec<Arc<dyn BlockDevice>> = alloc::vec![disk.clone()];
        ordered.extend(kids.iter().cloned());
        for dev in ordered {
            let is_disk = dev.kind() == DevKind::Disk;
            let mut r = DiskEntry::zeroed();
            fill_fixed(&mut r.name, dev.name().as_bytes());
            r.sectors = dev.sector_count();
            r.sector_size = dev.sector_size();
            r.bus = bus_of(disk.name());
            r.kind = if is_disk { DISK_KIND_DISK } else { DISK_KIND_PARTITION };
            r.flags = admin;
            if system {
                r.flags |= DISK_F_SYSTEM;
            }
            if dev.read_only() {
                r.flags |= DISK_F_READ_ONLY;
            }
            if involved(dev.name(), &busy) {
                r.flags |= DISK_F_BUSY;
            }
            let (model, type_name, gpt_label) = match dev.partition_info() {
                Some((parent, start, tdesc)) => {
                    fill_fixed(&mut r.parent, parent.as_bytes());
                    r.start_lba = start;
                    // Partition models read `Type "label"`.
                    let m = String::from(dev.model());
                    let lbl = m.split_once(" \"").map(|(_, l)| String::from(l.trim_end_matches('"'))).unwrap_or_default();
                    (String::from(disk.model()), tdesc, lbl)
                }
                None => (String::from(dev.model()), String::new(), String::new()),
            };
            fill_fixed(&mut r.model, model.as_bytes());
            fill_fixed(&mut r.type_name, type_name.as_bytes());
            if is_disk && !kids.is_empty() {
                r.flags |= DISK_F_HAS_PARTS;
            }
            let mp = mount_of(&mounts, dev.name());
            // Never probe a device being written (or the system disk's raw
            // sectors as a FAT volume).
            if !(r.flags & DISK_F_BUSY != 0) && !(system && is_disk) {
                let p = probe(&dev, is_disk && !kids.is_empty());
                r.fs = p.fs;
                r.scheme = p.scheme;
                let label = if p.label.is_empty() { gpt_label } else { p.label };
                fill_fixed(&mut r.label, label.as_bytes());
                if p.total > 0 {
                    r.total_bytes = p.total;
                    if let Some(free) = p.free {
                        r.free_bytes = free.min(p.total);
                        r.used_bytes = p.total - r.free_bytes;
                        r.flags |= DISK_F_USAGE;
                    }
                }
                let fat = matches!(p.fs, DISK_FS_FAT12 | DISK_FS_FAT16 | DISK_FS_FAT32);
                if fat && mp.is_none() && !system {
                    r.flags |= DISK_F_MOUNTABLE;
                }
            } else {
                fill_fixed(&mut r.label, gpt_label.as_bytes());
            }
            if let Some(mp) = mp {
                fill_fixed(&mut r.mounted_on, mp.as_bytes());
                r.flags |= DISK_F_MOUNTED;
            }
            out.push(r);
        }
        if system && sys_name.as_deref() == Some(disk.name()) {
            out.extend_from_slice(&system_volumes(disk, admin));
        }
    }
    let n = out.len().min(max as usize).min(MAX_RECORDS);
    if buf == 0 || n == 0 {
        return Ok(out.len() as i64);
    }
    let rec = core::mem::size_of::<DiskEntry>();
    let mut bytes = alloc::vec![0u8; n * rec];
    for (i, r) in out.iter().take(n).enumerate() {
        bytes[i * rec..(i + 1) * rec].copy_from_slice(rec_bytes(r));
    }
    copy_to_user(pid, buf, &bytes)?;
    Ok(n as i64)
}

// ── Data volume usage (fsd) ─────────────────────────────────────────────────

/// `disk_data_usage(out_ptr)` — asks fsd; blocks (SYS_RETRY) until it answers.
pub(super) fn sys_disk_data_usage(pid: ProcessId, out_ptr: u64) -> SyscallResult {
    super::copy::validate_user_range(pid, out_ptr, core::mem::size_of::<mikro_abi::StatFs>(), true)?;
    if !super::fs::fsd_serves("/Users") {
        return Err(SyscallError::ENOSYS); // fsd not up (yet)
    }
    match super::fsd::fs_rpc(pid, super::fsd::FS_OP_STATFS, "/Users", 0, 0, &[]) {
        super::fsd::FsRpc::Pending => Ok(super::SYS_RETRY),
        super::fsd::FsRpc::Done { status, data } => {
            if status == -22 {
                return Err(SyscallError::ENOSYS); // an fsd without STATFS
            }
            if status < 0 || data.len() < 48 {
                return Err(SyscallError::EIO);
            }
            let v = |k: usize| u64::from_le_bytes(data[k * 8..k * 8 + 8].try_into().unwrap_or([0; 8]));
            let (quota, used, blocks, alloc_blocks, inodes) = (v(0), v(1), v(2), v(3), v(4));
            let cap = quota.min(blocks * SECTOR_SIZE as u64).max(1);
            let used = used.max(alloc_blocks * SECTOR_SIZE as u64).min(cap);
            let mut st = mikro_abi::StatFs::zeroed();
            st.total_bytes = cap;
            st.used_bytes = used;
            st.free_bytes = cap - used;
            st.files = inodes as u32;
            st.block_size = SECTOR_SIZE as u32;
            copy_object_to_user(pid, out_ptr, &st)?;
            Ok(0)
        }
    }
}
