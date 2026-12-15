//! User-space filesystem-server RPC transport (R2-P1/P2).
//!
//! This is the channel that lets the kernel forward filesystem syscalls to a
//! Ring-3 server (`fsd`) — the core mechanism for pushing the filesystem out of
//! the kernel. A kernel FS syscall for a *served* path submits a request here and
//! blocks the caller (via `SYS_RETRY`); `fsd` pulls the request with
//! `SYS_FS_NEXT_REQ`, services it, and posts the reply with `SYS_FS_REPLY`, which
//! the kernel hands back to the (re-running) caller.
//!
//! Each caller gets its own request slot (keyed by pid — a process blocks on its
//! syscall, so at most one outstanding request per pid), and pending requests are
//! served FIFO. Multiple callers can therefore have requests in flight at once;
//! `fsd` processes them one at a time (it is single-threaded), so the kernel tracks
//! the single in-progress caller and routes each reply to it — no per-request id is
//! needed on the wire. The transport is generic: the full `/fsd` op set
//! (open/read/write/stat/readdir/unlink) is routed through it (see the `fsd_*`
//! helpers in `fs.rs`), so a real mutable filesystem is served from Ring-3 without
//! disturbing the boot-critical in-kernel VFS (which still owns /, /system, ...).
//!
//! Every request carries the caller's effective uid/gid (and a create mode), so
//! fsd stamps ownership on the inodes it creates; the kernel performs the
//! sandbox and DAC checks itself before forwarding (see `fs.rs`), using the
//! owner/mode fsd reports in its STAT reply (cached per caller here).
//!
//! Deadlines: a request whose fsd handler does not reply within
//! `REPLY_TIMEOUT_TICKS`, or that sits queued while fsd makes no progress
//! (dead or hung daemon), completes with `FS_ETIMEDOUT` / `FS_EIO` instead of
//! leaving the caller blocked forever (same idea as `msg_call`'s timeout).

use alloc::collections::{BTreeMap, VecDeque};
use alloc::string::String;
use alloc::vec::Vec;
use spin::Mutex;

use crate::kernel::scheduler::ProcessId;
use crate::kernel::security::Capability;

use super::abi::{SyscallError, SyscallResult};
use super::copy::{copy_from_user, copy_to_user};

/// FS operation codes (wire). Shared with the Ring-3 `fsd` server.
pub const FS_OP_STAT: u32 = 1;
pub const FS_OP_OPEN: u32 = 2;
pub const FS_OP_READ: u32 = 3;
pub const FS_OP_WRITE: u32 = 4;
pub const FS_OP_READDIR: u32 = 5;
pub const FS_OP_UNLINK: u32 = 6;
pub const FS_OP_LOCK: u32 = 7;
pub const FS_OP_MKDIR: u32 = 8;
/// Set owner and/or mode: arg0 = uid | gid << 32, arg1 = mode | flags << 16
/// (`SETOWNER_*`).
pub const FS_OP_SETOWNER: u32 = 9;
pub const SETOWNER_MODE: u64 = 1;
pub const SETOWNER_OWNER: u64 = 2;
/// Only apply to inodes that carry no ownership record yet (legacy FSD2).
pub const SETOWNER_LEGACY_ONLY: u64 = 4;
/// Volume usage (Disk Utility): reply = 6 × u64 LE (quota capacity, file
/// bytes, data blocks, allocated blocks, inodes used, inode count).
pub const FS_OP_STATFS: u32 = 10;

/// Status fsd-RPC callers see when the deadline passes / the daemon is gone.
pub const FS_ETIMEDOUT: i64 = -110;
pub const FS_EIO: i64 = -5;

const MAX_PATH: usize = 256;
/// Request header bytes on the wire (see `sys_fs_next_request`).
pub const WIRE_HDR: usize = 48;
// Transport chunk sizes — must match fsd's MAX_REPLY. Bigger chunks = far fewer
// kernel<->fsd round-trips per file (each round-trip costs ~a scheduler tick), the
// fix for slow exec-from-fsd / large reads. 3584 = 7 sectors, under one 4 KiB msg.
const MAX_PAYLOAD: usize = 3584;
pub(crate) const MAX_REPLY: usize = 3584;

const HZ: u64 = crate::kernel::interrupts::TIMER_FREQ_HZ;
/// fsd fetched the request but has not answered within this → ETIMEDOUT.
const REPLY_TIMEOUT_TICKS: u64 = 10 * HZ;
/// Request still queued and fsd has made no progress (no fetch/reply) for this
/// long → the daemon is hung → ETIMEDOUT.
const STALL_TIMEOUT_TICKS: u64 = 10 * HZ;
/// Absolute cap on a queued request (fsd alive but swamped, e.g. boot seeding).
const QUEUE_TIMEOUT_TICKS: u64 = 120 * HZ;
/// No fsd has ever polled (not started / failed to start) → give up after this.
const NO_DAEMON_TIMEOUT_TICKS: u64 = 60 * HZ;

#[derive(Clone, Copy, PartialEq, Eq)]
enum Phase {
    Pending,    // submitted, fsd hasn't fetched it
    InProgress, // fsd fetched it, hasn't replied
    Replied,    // fsd replied, caller hasn't consumed it
}

/// One caller's outstanding request + its reply.
struct FsEntry {
    phase: Phase,
    op: u32,
    path: [u8; MAX_PATH],
    path_len: usize,
    arg0: u64,
    arg1: u64,
    payload: Vec<u8>,
    /// Caller credentials + create mode, carried to fsd in the header.
    uid: u32,
    gid: u32,
    mode: u32,
    /// Tick the request was submitted / fetched by fsd.
    submitted: u64,
    fetched: u64,
    reply_status: i64,
    reply: Vec<u8>,
}

impl FsEntry {
    #[allow(clippy::too_many_arguments)]
    fn new(op: u32, path: &str, arg0: u64, arg1: u64, payload: &[u8], uid: u32, gid: u32, mode: u32) -> Self {
        let pb = path.as_bytes();
        let n = pb.len().min(MAX_PATH);
        let plen = payload.len().min(MAX_PAYLOAD);
        let mut e = FsEntry {
            phase: Phase::Pending,
            op,
            path: [0; MAX_PATH],
            path_len: n,
            arg0,
            arg1,
            payload: payload[..plen].to_vec(),
            uid,
            gid,
            mode,
            submitted: crate::kernel::interrupts::get_ticks(),
            fetched: 0,
            reply_status: 0,
            reply: Vec::new(),
        };
        e.path[..n].copy_from_slice(&pb[..n]);
        e
    }
}

struct FsQueue {
    /// Per-caller request slots (pid → entry).
    entries: BTreeMap<ProcessId, FsEntry>,
    /// FIFO of callers whose request is Pending (not yet fetched by fsd).
    pending: VecDeque<ProcessId>,
    /// The caller fsd is currently serving (one at a time → reply routes here).
    in_progress: Option<ProcessId>,
    /// The fsd daemon's pid (recorded when it polls for requests). Used to wake it
    /// the instant a request is enqueued, instead of waiting for its next poll tick.
    daemon_pid: Option<ProcessId>,
    /// Tick of the daemon's last fetch or reply (liveness for deadlines).
    last_activity: u64,
}

impl FsQueue {
    const fn new() -> Self {
        FsQueue {
            entries: BTreeMap::new(),
            pending: VecDeque::new(),
            in_progress: None,
            daemon_pid: None,
            last_activity: 0,
        }
    }

    /// Complete `caller`'s in-flight request with `status` (daemon died /
    /// timed out) so it stops waiting. Returns the caller to wake, if any.
    fn fail_in_progress(&mut self, status: i64) -> Option<ProcessId> {
        let caller = self.in_progress.take()?;
        if caller >= SEED_CALLER_BASE {
            self.entries.remove(&caller);
            return None;
        }
        let e = self.entries.get_mut(&caller)?;
        e.phase = Phase::Replied;
        e.reply_status = status;
        e.reply = Vec::new();
        Some(caller)
    }
}

impl FsQueue {
    /// The next request for fsd. User requests go before queued *seed* writes
    /// (the boot-time copy of ~5 MiB of /Applications after a fresh format or a
    /// rebuilt kernel), so opening a folder doesn't wait a minute behind it.
    /// Ordering is kept where it matters: a user request is not moved ahead of
    /// a seed write to the same path, an ancestor directory or a descendant.
    /// With no user request waiting, seeds drain in FIFO order as before.
    fn next_caller(&mut self) -> Option<ProcessId> {
        // Drop callers that vanished (exited / timed out) from the front.
        while let Some(&c) = self.pending.front() {
            if self.entries.contains_key(&c) {
                break;
            }
            self.pending.pop_front();
        }
        let &front = self.pending.front()?;
        if front < SEED_CALLER_BASE {
            return self.pending.pop_front();
        }
        let mut pick = None;
        for (i, &c) in self.pending.iter().enumerate() {
            if c >= SEED_CALLER_BASE {
                continue;
            }
            let Some(e) = self.entries.get(&c) else { continue };
            let path = &e.path[..e.path_len];
            let blocked = self.pending.iter().take(i).any(|&sc| {
                sc >= SEED_CALLER_BASE && self.entries.get(&sc).map_or(false, |se| paths_overlap(path, &se.path[..se.path_len]))
            });
            if !blocked {
                pick = Some(i);
            }
            break; // only the oldest user request may jump the queue
        }
        match pick {
            Some(i) => self.pending.remove(i),
            None => self.pending.pop_front(),
        }
    }
}

/// `a` and `b` name the same node, or one is a directory containing the other.
fn paths_overlap(a: &[u8], b: &[u8]) -> bool {
    let (short, long) = if a.len() <= b.len() { (a, b) } else { (b, a) };
    long.starts_with(short) && (long.len() == short.len() || long[short.len()] == b'/' || short.ends_with(b"/"))
}

static FS: Mutex<FsQueue> = Mutex::new(FsQueue::new());

fn is_alive(pid: ProcessId) -> bool {
    use crate::kernel::process::{ProcessState, PROCESS_MANAGER};
    PROCESS_MANAGER
        .lock()
        .get_process(pid)
        .map_or(false, |p| p.state != ProcessState::Terminated)
}

/// Effective (uid, gid) of `pid`, or the `nobody` sentinel when it has none.
pub(super) fn caller_ids(pid: ProcessId) -> (u32, u32) {
    crate::kernel::security::SECURITY
        .read()
        .get_context(pid)
        .map_or((u32::MAX, u32::MAX), |c| (c.euid as u32, c.egid as u32))
}

/// Outcome of an FS RPC attempt by a kernel syscall.
pub enum FsRpc {
    /// Request submitted / awaiting reply — caller should return `SYS_RETRY`.
    Pending,
    /// fsd replied (or the request timed out: `status == FS_ETIMEDOUT`).
    Done { status: i64, data: Vec<u8> },
}

/// Submit (first call) or poll (subsequent calls) an FS request for `pid`. Idempotent
/// per caller: re-running the same syscall won't resubmit while a reply is pending.
/// Multiple callers may have requests outstanding concurrently (per-caller slots).
/// `payload` carries inbound bulk data (e.g. write bytes); empty otherwise.
pub(super) fn fs_rpc(pid: ProcessId, op: u32, path: &str, arg0: u64, arg1: u64, payload: &[u8]) -> FsRpc {
    fs_rpc_mode(pid, op, path, arg0, arg1, payload, 0)
}

/// `fs_rpc` with an explicit create mode (0 = fsd default: 0644 file / 0755 dir).
pub(super) fn fs_rpc_mode(pid: ProcessId, op: u32, path: &str, arg0: u64, arg1: u64, payload: &[u8], mode: u32) -> FsRpc {
    let now = crate::kernel::interrupts::get_ticks();
    let mut s = FS.lock();
    if let Some(e) = s.entries.get(&pid) {
        let timed_out = match e.phase {
            Phase::Replied => {
                let e = s.entries.remove(&pid).unwrap();
                return FsRpc::Done { status: e.reply_status, data: e.reply };
            }
            Phase::InProgress => now.saturating_sub(e.fetched) > REPLY_TIMEOUT_TICKS,
            Phase::Pending => {
                let waited = now.saturating_sub(e.submitted);
                match s.daemon_pid {
                    None => waited > NO_DAEMON_TIMEOUT_TICKS,
                    Some(d) => {
                        waited > QUEUE_TIMEOUT_TICKS
                            || (waited > STALL_TIMEOUT_TICKS
                                && now.saturating_sub(s.last_activity) > STALL_TIMEOUT_TICKS)
                            || !is_alive(d)
                    }
                }
            }
        };
        if !timed_out {
            return FsRpc::Pending;
        }
        let was_in_progress = e.phase == Phase::InProgress;
        s.entries.remove(&pid);
        s.pending.retain(|p| *p != pid);
        if s.in_progress == Some(pid) {
            s.in_progress = None; // a late reply from fsd is discarded
        }
        crate::serial_println!(
            "[fsd-rpc] pid {} request {} timed out ({}) -> ETIMEDOUT",
            pid,
            if was_in_progress { "in fsd" } else { "queued" },
            if was_in_progress { "no reply" } else { "fsd not making progress" }
        );
        return FsRpc::Done { status: FS_ETIMEDOUT, data: Vec::new() };
    }
    // First call for this pid — enqueue a Pending request.
    let (uid, gid) = caller_ids(pid);
    s.entries.insert(pid, FsEntry::new(op, path, arg0, arg1, payload, uid, gid, mode));
    s.pending.push_back(pid);
    // Wake the fsd daemon now so it services this request immediately instead of on
    // its next poll tick. Drop the FS lock first (wake takes SCHEDULER/PROCESS_MANAGER).
    let daemon = s.daemon_pid;
    drop(s);
    if let Some(d) = daemon {
        crate::kernel::scheduler::wake_sleeper(d);
    }
    FsRpc::Pending
}

/// Synthetic caller-id base for kernel-originated *seed* writes (the initrd→fsd
/// pivot handoff). These requests have no user caller to consume the reply, so
/// `sys_fs_reply` discards their entries. Each seed chunk gets a unique id from
/// `SEED_SEQ` so many can be queued at once (per-caller slots are keyed by id).
const SEED_CALLER_BASE: ProcessId = 0xFFFF_FFFF_0000_0000;
static SEED_SEQ: core::sync::atomic::AtomicU64 = core::sync::atomic::AtomicU64::new(0);

/// Queue one fire-and-forget kernel request (seed).
#[allow(clippy::too_many_arguments)]
fn enqueue_seed(op: u32, path: &str, arg0: u64, arg1: u64, payload: &[u8], uid: u32, gid: u32, mode: u32) {
    let pid = SEED_CALLER_BASE + SEED_SEQ.fetch_add(1, core::sync::atomic::Ordering::Relaxed);
    let entry = FsEntry::new(op, path, arg0, arg1, payload, uid, gid, mode);
    let mut s = FS.lock();
    s.entries.insert(pid, entry);
    s.pending.push_back(pid);
}

/// Enqueue a kernel-originated write of `data` to `path` in fsd (fire-and-forget).
/// Used to *seed* a pivoted subtree's resident contents into fsd before the live
/// mount table starts routing that subtree to it. Chunked to the payload limit;
/// fsd processes these like any write (FIFO, ahead of later user requests).
/// A file created by the seed is owned by root (fsd default mode).
pub fn seed_write(path: &str, data: &[u8]) {
    seed_write_owned(path, data, 0, 0, 0);
}

/// `seed_write` with the owner/mode a newly created file gets.
pub fn seed_write_owned(path: &str, data: &[u8], uid: u32, gid: u32, mode: u32) {
    // An empty file still needs one (zero-length) write so fsd creates it.
    let mut chunks = data.chunks(MAX_PAYLOAD);
    let mut off = 0u64;
    loop {
        let chunk: &[u8] = chunks.next().unwrap_or(&[]);
        enqueue_seed(FS_OP_WRITE, path, off, chunk.len() as u64, chunk, uid, gid, mode);
        off += chunk.len() as u64;
        if off as usize >= data.len() {
            break;
        }
    }
}

/// Enqueue a kernel-originated `mkdir` of `path` in fsd (fire-and-forget), used to
/// seed a pivoted subtree's directories (including empty ones — the gating piece for
/// pivoting `/Users`), owned by `uid:gid` with `mode` (0 = 0755).
pub fn seed_mkdir_owned(path: &str, uid: u32, gid: u32, mode: u32) {
    enqueue_seed(FS_OP_MKDIR, path, mode as u64, 0, &[], uid, gid, mode);
}

/// Enqueue a kernel-originated owner/mode update (`FS_OP_SETOWNER`). With
/// `SETOWNER_LEGACY_ONLY` it only stamps inodes that have no ownership record
/// yet — used on remount to migrate pre-ownership FSD2 volumes from the
/// resident tree's metadata (e.g. `/Users/user` → its user).
pub fn seed_setowner(path: &str, uid: u32, gid: u32, mode: u16, flags: u64) {
    let arg0 = uid as u64 | ((gid as u64) << 32);
    let arg1 = mode as u64 | (flags << 16);
    enqueue_seed(FS_OP_SETOWNER, path, arg0, arg1, &[], 0, 0, 0);
}

/// Enqueue a kernel-originated `unlink` of `path` in fsd (fire-and-forget). Used
/// when *refreshing* a seeded file: fsd's write op never shrinks an inode, so a
/// rebuilt binary that got smaller must replace the old file outright — otherwise
/// stale tail bytes survive the re-seed and the ELF fails signature verification.
pub fn seed_unlink(path: &str) {
    enqueue_seed(FS_OP_UNLINK, path, 0, 0, &[], 0, 0, 0);
}

/// If `pid` (the dying process) had an FS request outstanding, drop it so the queue
/// doesn't wedge. If `pid` is the fsd daemon itself, fail the request it was
/// serving (EIO) so that caller does not wait for the deadline. Called from
/// process teardown.
pub fn release_process(pid: ProcessId) {
    let mut wake = None;
    {
        let mut s = FS.lock();
        s.entries.remove(&pid);
        s.pending.retain(|p| *p != pid);
        if s.in_progress == Some(pid) {
            s.in_progress = None;
        }
        if s.daemon_pid == Some(pid) {
            wake = s.fail_in_progress(FS_EIO);
            s.daemon_pid = None;
        }
    }
    meta_clear(pid);
    READDIR_OK.lock().remove(&pid);
    if let Some(c) = wake {
        crate::kernel::scheduler::wake_sleeper(c);
    }
}

/// `fs_next_request(buf, cap)` — fsd pulls the next pending request into `buf`.
/// Wire layout (header `WIRE_HDR` = 48 bytes): op u32, path_len u32,
/// payload_len u32, pad u32, arg0 u64, arg1 u64, uid u32, gid u32, mode u32,
/// reserved u32; then path bytes, then payload bytes. Returns the wire byte
/// count, or 0 if nothing is pending. fsd must reply before pulling the next
/// request (the kernel routes the reply to the single in-progress caller).
pub(super) fn sys_fs_next_request(pid: ProcessId, buf: u64, cap: u64) -> SyscallResult {
    crate::kernel::security::check_permission(pid, Capability::HW_BLOCK)?;
    let now = crate::kernel::interrupts::get_ticks();
    let mut s = FS.lock();
    let mut wake = None;
    if s.daemon_pid.map_or(false, |d| d != pid) && s.in_progress.is_some() {
        // A restarted fsd: the old daemon died mid-request — fail that caller.
        wake = s.fail_in_progress(FS_EIO);
    }
    s.daemon_pid = Some(pid); // remember the daemon so submitters can wake it
    s.last_activity = now;
    let result = (|| {
        if s.in_progress.is_some() {
            return Ok(0); // a request is still being served — reply first
        }
        let Some(caller) = s.next_caller() else { return Ok(0) };
        let wire = {
            let e = s.entries.get_mut(&caller).unwrap();
            e.phase = Phase::InProgress;
            e.fetched = now;
            let mut wire = Vec::with_capacity(WIRE_HDR + e.path_len + e.payload.len());
            wire.extend_from_slice(&e.op.to_le_bytes());
            wire.extend_from_slice(&(e.path_len as u32).to_le_bytes());
            wire.extend_from_slice(&(e.payload.len() as u32).to_le_bytes());
            wire.extend_from_slice(&0u32.to_le_bytes()); // pad
            wire.extend_from_slice(&e.arg0.to_le_bytes());
            wire.extend_from_slice(&e.arg1.to_le_bytes());
            wire.extend_from_slice(&e.uid.to_le_bytes());
            wire.extend_from_slice(&e.gid.to_le_bytes());
            wire.extend_from_slice(&e.mode.to_le_bytes());
            wire.extend_from_slice(&0u32.to_le_bytes()); // reserved
            wire.extend_from_slice(&e.path[..e.path_len]);
            wire.extend_from_slice(&e.payload);
            wire
        };
        if wire.len() > cap as usize {
            // requeue and fail
            if let Some(e) = s.entries.get_mut(&caller) {
                e.phase = Phase::Pending;
            }
            s.pending.push_front(caller);
            return Err(SyscallError::EINVAL);
        }
        copy_to_user(pid, buf, &wire)?;
        s.in_progress = Some(caller);
        Ok(wire.len() as i64)
    })();
    drop(s);
    if let Some(c) = wake {
        crate::kernel::scheduler::wake_sleeper(c);
    }
    result
}

/// `fs_reply(status, data, len)` — fsd posts the reply for the in-flight request.
pub(super) fn sys_fs_reply(pid: ProcessId, status: i64, data_ptr: u64, data_len: u64) -> SyscallResult {
    crate::kernel::security::check_permission(pid, Capability::HW_BLOCK)?;
    if data_len as usize > MAX_REPLY {
        return Err(SyscallError::EINVAL);
    }
    let data = copy_from_user(pid, data_ptr, data_len as usize, MAX_REPLY)?;
    let mut s = FS.lock();
    s.last_activity = crate::kernel::interrupts::get_ticks();
    let caller = match s.in_progress.take() {
        Some(c) => c,
        None => return Err(SyscallError::EINVAL), // timed out meanwhile: discard
    };
    let mut wake: Option<ProcessId> = None;
    if caller >= SEED_CALLER_BASE {
        // Kernel seed write: no consumer for the reply — just drop the slot.
        s.entries.remove(&caller);
    } else if let Some(e) = s.entries.get_mut(&caller) {
        e.reply_status = status;
        e.reply = data;
        e.phase = Phase::Replied;
        wake = Some(caller); // wake the blocked caller to consume the reply now
    }
    // Drop the FS lock before waking (wake takes SCHEDULER/PROCESS_MANAGER).
    drop(s);
    if let Some(c) = wake {
        crate::kernel::scheduler::wake_sleeper(c);
    }
    Ok(0)
}

// ── Per-caller metadata cache for the kernel-side DAC checks ─────────────────
//
// A permission-checked fsd syscall first STATs the path (and, to create or
// remove, its parent) over the same per-caller RPC slot, then sends the real
// operation. Because the syscall re-runs on `SYS_RETRY`, each STAT result is
// cached here so the re-run proceeds to the next step; the cache is cleared
// when the syscall finishes (and on process exit).

/// Owner/mode/kind of an fsd path as reported by fsd's STAT reply.
#[derive(Clone, Copy, Default, Debug)]
pub(super) struct FsdMeta {
    pub exists: bool,
    pub is_dir: bool,
    pub size: u64,
    pub mode: u16,
    pub uid: u32,
    pub gid: u32,
}

impl FsdMeta {
    /// Decode a STAT reply: size u64, kind u8 (1 = dir), then (new fsd)
    /// mode u16, uid u32, gid u32. An old-format reply (9 bytes) gets the
    /// legacy defaults: root-owned, 0755 dir / 0644 file.
    pub fn from_stat(status: i64, data: &[u8]) -> FsdMeta {
        if status != 0 || data.len() < 9 {
            return FsdMeta::default();
        }
        let is_dir = data[8] == 1;
        let mut m = FsdMeta {
            exists: true,
            is_dir,
            size: u64::from_le_bytes(data[0..8].try_into().unwrap_or([0; 8])),
            mode: if is_dir { 0o755 } else { 0o644 },
            uid: 0,
            gid: 0,
        };
        if data.len() >= 19 {
            m.mode = u16::from_le_bytes([data[9], data[10]]) & 0o7777;
            m.uid = u32::from_le_bytes(data[11..15].try_into().unwrap_or([0; 4]));
            m.gid = u32::from_le_bytes(data[15..19].try_into().unwrap_or([0; 4]));
        }
        m
    }
}

static META: Mutex<BTreeMap<ProcessId, Vec<(String, FsdMeta)>>> = Mutex::new(BTreeMap::new());
/// Directory a caller last passed the readdir DAC check for (index-addressed
/// readdir re-checks only when the listing restarts at index 0 or changes dir).
static READDIR_OK: Mutex<BTreeMap<ProcessId, String>> = Mutex::new(BTreeMap::new());

pub(super) fn meta_cached(pid: ProcessId, path: &str) -> Option<FsdMeta> {
    META.lock().get(&pid).and_then(|v| v.iter().find(|(p, _)| p == path).map(|(_, m)| *m))
}

pub(super) fn meta_store(pid: ProcessId, path: &str, m: FsdMeta) {
    META.lock().entry(pid).or_default().push((String::from(path), m));
}

pub(super) fn meta_clear(pid: ProcessId) {
    META.lock().remove(&pid);
}

pub(super) fn readdir_ok(pid: ProcessId, path: &str) -> bool {
    READDIR_OK.lock().get(&pid).map_or(false, |p| p == path)
}

pub(super) fn set_readdir_ok(pid: ProcessId, path: Option<&str>) {
    let mut r = READDIR_OK.lock();
    match path {
        Some(p) => {
            r.insert(pid, String::from(p));
        }
        None => {
            r.remove(&pid);
        }
    }
}
