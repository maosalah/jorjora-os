//! Per-process file-descriptor table.
//!
//! A descriptor is either a path-backed open file (`FileState`) or a kernel
//! socket id — both share the fd space so `read`/`write`/`close` work on either.
//! Pipe ends (`syscall::pipe`) are a third kind; they are refcounted through
//! `Arc`, so a descriptor cloned by `dup2` or handed to a spawned child shares
//! the same end, and the end closes when its last descriptor is dropped.
//! `FD_TABLES` maps each process to its `ProcessFdTable`; the file/socket/process
//! syscall bodies allocate and look up descriptors here, and the process-exit path
//! drains a dying process's table (closing its sockets) via `close_process_files`
//! in the parent module. Visibility is `pub(super)`: this is syscall-internal
//! state, not a public kernel API.

use alloc::collections::BTreeMap;
use alloc::string::String;
use alloc::sync::Arc;
use alloc::vec::Vec;
use lazy_static::lazy_static;
use spin::Mutex;

use crate::kernel::scheduler::ProcessId;

use super::abi::{SyscallError, MAX_FDS_PER_PROCESS};
use super::pipe::{PipeReader, PipeWriter};

/// Per-open-file state (the classic path-backed descriptor).
#[derive(Debug, Clone)]
pub(super) struct FileState {
    pub(super) path: String,
    pub(super) offset: usize,
    pub(super) readable: bool,
    pub(super) writable: bool,
    pub(super) append: bool,
}

/// What a file descriptor refers to. Sockets share the same fd space as files
/// so read()/write()/close() work transparently on them.
#[derive(Debug, Clone)]
pub(super) enum FdKind {
    File(FileState),
    /// A network socket, identified by its kernel socket id.
    Socket(u32),
    /// The read end of a pipe.
    PipeRead(Arc<PipeReader>),
    /// The write end of a pipe.
    PipeWrite(Arc<PipeWriter>),
}

#[derive(Debug, Clone)]
pub(super) struct FileDescriptor {
    kind: FdKind,
}

impl FileDescriptor {
    pub(super) fn file(state: FileState) -> Self {
        FileDescriptor { kind: FdKind::File(state) }
    }

    pub(super) fn socket(id: u32) -> Self {
        FileDescriptor { kind: FdKind::Socket(id) }
    }

    pub(super) fn pipe_read(end: Arc<PipeReader>) -> Self {
        FileDescriptor { kind: FdKind::PipeRead(end) }
    }

    pub(super) fn pipe_write(end: Arc<PipeWriter>) -> Self {
        FileDescriptor { kind: FdKind::PipeWrite(end) }
    }

    /// Borrow the file state, or ESPIPE if this fd is a socket or a pipe.
    pub(super) fn as_file(&self) -> Result<&FileState, SyscallError> {
        match &self.kind {
            FdKind::File(f) => Ok(f),
            _ => Err(SyscallError::ESPIPE),
        }
    }

    pub(super) fn as_file_mut(&mut self) -> Result<&mut FileState, SyscallError> {
        match &mut self.kind {
            FdKind::File(f) => Ok(f),
            _ => Err(SyscallError::ESPIPE),
        }
    }

    pub(super) fn socket_id(&self) -> Option<u32> {
        match self.kind {
            FdKind::Socket(id) => Some(id),
            _ => None,
        }
    }

    /// The pipe read end behind this fd, if it is one.
    pub(super) fn pipe_reader(&self) -> Option<Arc<PipeReader>> {
        match &self.kind {
            FdKind::PipeRead(end) => Some(end.clone()),
            _ => None,
        }
    }

    /// The pipe write end behind this fd, if it is one.
    pub(super) fn pipe_writer(&self) -> Option<Arc<PipeWriter>> {
        match &self.kind {
            FdKind::PipeWrite(end) => Some(end.clone()),
            _ => None,
        }
    }
}

#[derive(Debug, Clone)]
pub(super) struct ProcessFdTable {
    pub(super) fds: Vec<Option<FileDescriptor>>,
    /// Descriptors marked close-on-exec (`fd_cloexec`); closed by `execve`.
    /// A slot's flag is dropped whenever the slot is (re)filled or closed, so
    /// a reused fd number never inherits a stale flag (dup2 clears it, POSIX).
    pub(super) cloexec: alloc::collections::BTreeSet<i32>,
}

impl ProcessFdTable {
    pub(super) fn new() -> Self {
        let mut fds = Vec::new();
        fds.push(None); // stdin
        fds.push(None); // stdout
        fds.push(None); // stderr
        ProcessFdTable { fds, cloexec: alloc::collections::BTreeSet::new() }
    }

    pub(super) fn alloc(&mut self, desc: FileDescriptor) -> Result<i32, SyscallError> {
        for fd in 3..self.fds.len() {
            if self.fds[fd].is_none() {
                self.fds[fd] = Some(desc);
                self.cloexec.remove(&(fd as i32));
                return Ok(fd as i32);
            }
        }

        if self.fds.len() >= MAX_FDS_PER_PROCESS {
            return Err(SyscallError::EMFILE);
        }

        let fd = self.fds.len();
        self.fds.push(Some(desc));
        self.cloexec.remove(&(fd as i32));
        Ok(fd as i32)
    }

    /// Number of socket descriptors this process currently holds (for the
    /// per-process socket quota, 3.4).
    pub(super) fn socket_count(&self) -> usize {
        self.fds
            .iter()
            .filter(|slot| slot.as_ref().and_then(|d| d.socket_id()).is_some())
            .count()
    }

    pub(super) fn get(&self, fd: i32) -> Result<&FileDescriptor, SyscallError> {
        if fd < 0 {
            return Err(SyscallError::EBADF);
        }
        self.fds
            .get(fd as usize)
            .and_then(|slot| slot.as_ref())
            .ok_or(SyscallError::EBADF)
    }

    pub(super) fn get_mut(&mut self, fd: i32) -> Result<&mut FileDescriptor, SyscallError> {
        if fd < 0 {
            return Err(SyscallError::EBADF);
        }
        self.fds
            .get_mut(fd as usize)
            .and_then(|slot| slot.as_mut())
            .ok_or(SyscallError::EBADF)
    }

    /// True when `fd` holds a descriptor. For 0/1/2 this means the standard
    /// stream was redirected (`dup2` or spawn-time stdio); an empty slot keeps
    /// the console / terminal-capture behaviour.
    pub(super) fn is_open(&self, fd: i32) -> bool {
        fd >= 0 && self.fds.get(fd as usize).map_or(false, |slot| slot.is_some())
    }

    /// Install `desc` at exactly `fd` (growing the table), returning whatever was
    /// there before. Used by `dup2` and to seed a spawned child's stdio.
    pub(super) fn install(&mut self, fd: i32, desc: FileDescriptor) -> Result<Option<FileDescriptor>, SyscallError> {
        if fd < 0 || fd as usize >= MAX_FDS_PER_PROCESS {
            return Err(SyscallError::EBADF);
        }
        let idx = fd as usize;
        while self.fds.len() <= idx {
            self.fds.push(None);
        }
        self.cloexec.remove(&fd);
        Ok(self.fds[idx].replace(desc))
    }

    /// Close `fd`. Slots 0/1/2 can only be closed once redirected (an empty
    /// standard slot is EBADF, as before).
    pub(super) fn close(&mut self, fd: i32) -> Result<FileDescriptor, SyscallError> {
        if fd < 0 {
            return Err(SyscallError::EBADF);
        }
        self.cloexec.remove(&fd);
        self.fds
            .get_mut(fd as usize)
            .and_then(|slot| slot.take())
            .ok_or(SyscallError::EBADF)
    }
}

lazy_static! {
    pub(super) static ref FD_TABLES: Mutex<BTreeMap<ProcessId, ProcessFdTable>> =
        Mutex::new(BTreeMap::new());
}
