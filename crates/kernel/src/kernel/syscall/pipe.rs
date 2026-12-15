//! Anonymous pipes and fd duplication (`pipe`, `dup2`).
//!
//! A pipe is a bounded byte ring (`PIPE_CAP`) shared by one read end and one
//! write end. Each end is an `Arc` stored in the fd table (`FdKind::PipeRead` /
//! `FdKind::PipeWrite`); `dup2` and spawn-time stdio just clone the `Arc`, so an
//! end is closed when its *last* descriptor goes away (close, or the process-exit
//! table teardown in `close_process_files`) and its `Drop` marks the pipe.
//!
//! Blocking uses the kernel wait queues (`kernel::waitq`): an empty read queues
//! the reader on the pipe's "data" queue and a full write the writer on its
//! "space" queue, then returns `SYS_BLOCK`; the gate blocks the task (no
//! polling) and the call re-runs once a write / read / close of the other end
//! wakes it.
//! A read on an empty pipe whose writers are all gone returns 0 (EOF); a write
//! once every reader is gone returns `EPIPE`.

use alloc::collections::VecDeque;
use alloc::sync::Arc;
use core::fmt;
use spin::Mutex;

use crate::kernel::scheduler::ProcessId;

use super::abi::{SyscallError, SyscallResult, MAX_IO_SIZE};
use super::copy::*;
use super::fd::*;
use super::SYS_BLOCK;
use crate::kernel::waitq::{self, WaitKey};

/// Capacity of one pipe's buffer. Equal to `MAX_IO_SIZE`, so any single
/// `write` fits an empty pipe and can be made atomic (all-or-wait).
pub(super) const PIPE_CAP: usize = 64 * 1024;

/// `-EPIPE`. Not a `SyscallError` variant (that enum lives outside this
/// module); returned as a raw value, which the dispatcher passes through.
const EPIPE_RAW: i64 = -32;

struct PipeState {
    data: VecDeque<u8>,
    readers_closed: bool,
    writers_closed: bool,
}

pub(super) struct Pipe {
    state: Mutex<PipeState>,
}

/// The read end. Dropped when its last fd is closed.
pub(super) struct PipeReader {
    pipe: Arc<Pipe>,
}

/// The write end. Dropped when its last fd is closed.
pub(super) struct PipeWriter {
    pipe: Arc<Pipe>,
}

impl Pipe {
    /// Wait-queue identity of this pipe (its address; stable while an end lives).
    fn id(&self) -> u64 {
        self as *const Pipe as u64
    }
}

impl Drop for PipeReader {
    fn drop(&mut self) {
        {
            let mut st = self.pipe.state.lock();
            st.readers_closed = true;
            // Nobody can read it any more: free the buffer now.
            st.data = VecDeque::new();
        }
        // Blocked writers must see EPIPE. Deferred (≤ 1 tick): a Drop can run
        // during process teardown under other kernel locks.
        waitq::wake_deferred(WaitKey::pipe_space(self.pipe.id()));
    }
}

impl Drop for PipeWriter {
    fn drop(&mut self) {
        self.pipe.state.lock().writers_closed = true;
        // Blocked readers must see EOF (deferred, see PipeReader::drop).
        waitq::wake_deferred(WaitKey::pipe_data(self.pipe.id()));
    }
}

impl fmt::Debug for PipeReader {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("PipeReader")
    }
}

impl fmt::Debug for PipeWriter {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("PipeWriter")
    }
}

fn new_pipe() -> (Arc<PipeReader>, Arc<PipeWriter>) {
    let pipe = Arc::new(Pipe {
        state: Mutex::new(PipeState {
            data: VecDeque::new(),
            readers_closed: false,
            writers_closed: false,
        }),
    });
    (
        Arc::new(PipeReader { pipe: pipe.clone() }),
        Arc::new(PipeWriter { pipe }),
    )
}

/// sys_pipe(fds_ptr) -> 0. Writes `[read_fd, write_fd]` (two `i32`) to `fds_ptr`.
pub(super) fn sys_pipe(pid: ProcessId, fds_ptr: u64) -> SyscallResult {
    validate_user_range(pid, fds_ptr, 8, true)?;
    let (r, w) = new_pipe();
    let (rfd, wfd) = {
        let mut tables = FD_TABLES.lock();
        let table = tables.entry(pid).or_insert_with(ProcessFdTable::new);
        let rfd = table.alloc(FileDescriptor::pipe_read(r))?;
        match table.alloc(FileDescriptor::pipe_write(w)) {
            Ok(wfd) => (rfd, wfd),
            Err(e) => {
                let _ = table.close(rfd);
                return Err(e);
            }
        }
    };
    let mut out = [0u8; 8];
    out[..4].copy_from_slice(&rfd.to_le_bytes());
    out[4..].copy_from_slice(&wfd.to_le_bytes());
    if let Err(e) = copy_to_user(pid, fds_ptr, &out) {
        let mut tables = FD_TABLES.lock();
        if let Some(table) = tables.get_mut(&pid) {
            let _ = table.close(rfd);
            let _ = table.close(wfd);
        }
        return Err(e);
    }
    Ok(0)
}

/// sys_dup2(old, new) -> new. Makes `new` refer to the same open file / pipe end
/// as `old` (closing what `new` held). Sockets can't be duplicated (their
/// teardown is tied to a single fd), and `new` may not currently hold a socket.
pub(super) fn sys_dup2(pid: ProcessId, old: i32, new: i32) -> SyscallResult {
    let replaced = {
        let mut tables = FD_TABLES.lock();
        let table = tables.entry(pid).or_insert_with(ProcessFdTable::new);
        let desc = table.get(old)?.clone();
        if old == new {
            return Ok(new as i64);
        }
        if desc.socket_id().is_some() {
            return Err(SyscallError::EINVAL);
        }
        if table.get(new).ok().and_then(|d| d.socket_id()).is_some() {
            return Err(SyscallError::EBUSY);
        }
        table.install(new, desc)?
    };
    // Drop a replaced pipe end outside the FD_TABLES lock.
    drop(replaced);
    Ok(new as i64)
}

/// The pipe read end at `fd`, if `fd` is one.
pub(super) fn reader_at(pid: ProcessId, fd: i32) -> Option<Arc<PipeReader>> {
    let tables = FD_TABLES.lock();
    tables.get(&pid)?.get(fd).ok()?.pipe_reader()
}

/// The pipe write end at `fd`, if `fd` is one.
pub(super) fn writer_at(pid: ProcessId, fd: i32) -> Option<Arc<PipeWriter>> {
    let tables = FD_TABLES.lock();
    tables.get(&pid)?.get(fd).ok()?.pipe_writer()
}

/// True when `pid` has a descriptor installed at `fd` (used for 0/1/2: an
/// installed descriptor means the stream is redirected).
pub(super) fn fd_redirected(pid: ProcessId, fd: i32) -> bool {
    FD_TABLES.lock().get(&pid).map_or(false, |t| t.is_open(fd))
}

/// read() on a pipe: up to `count` bytes; 0 at EOF; blocks (wait queue) while
/// empty with a live writer.
pub(super) fn pipe_read(pid: ProcessId, end: &PipeReader, buf_ptr: u64, count: u64) -> SyscallResult {
    let max = core::cmp::min(count as usize, MAX_IO_SIZE);
    if max == 0 {
        return Ok(0);
    }
    validate_user_range(pid, buf_ptr, max, true)?;
    let bytes: alloc::vec::Vec<u8> = {
        let mut st = end.pipe.state.lock();
        if st.data.is_empty() {
            if st.writers_closed {
                return Ok(0);
            }
            // Queue under the pipe lock: a writer appends under it and wakes
            // after, so its wake can't be missed.
            waitq::prepare(super::thread::caller_tid(pid), WaitKey::pipe_data(end.pipe.id()));
            return Ok(SYS_BLOCK);
        }
        let n = max.min(st.data.len());
        st.data.drain(..n).collect()
    };
    // Space freed: let blocked writers retry.
    waitq::wake_all(WaitKey::pipe_space(end.pipe.id()));
    copy_to_user(pid, buf_ptr, &bytes)?;
    Ok(bytes.len() as i64)
}

/// write() on a pipe: atomic for writes up to `PIPE_CAP` (waits until the whole
/// write fits); EPIPE once every reader is gone.
pub(super) fn pipe_write(pid: ProcessId, end: &PipeWriter, buf_ptr: u64, count: u64) -> SyscallResult {
    let data = copy_from_user(pid, buf_ptr, count as usize, MAX_IO_SIZE)?;
    if data.is_empty() {
        return Ok(0);
    }
    let n = {
        let mut st = end.pipe.state.lock();
        if st.readers_closed {
            return Ok(EPIPE_RAW);
        }
        let space = PIPE_CAP.saturating_sub(st.data.len());
        let fits = if data.len() <= PIPE_CAP { space >= data.len() } else { space > 0 };
        if !fits {
            waitq::prepare(super::thread::caller_tid(pid), WaitKey::pipe_space(end.pipe.id()));
            return Ok(SYS_BLOCK);
        }
        let n = if data.len() <= PIPE_CAP { data.len() } else { space };
        st.data.extend(data[..n].iter().copied());
        n
    };
    // Data available: wake blocked readers.
    waitq::wake_all(WaitKey::pipe_data(end.pipe.id()));
    Ok(n as i64)
}
