//! USB Video Class (UVC) camera support — the kernel-side glue.
//!
//! The protocol logic (descriptor parsing, format/alt-setting choice, probe/
//! commit encoding, payload-header stripping and frame assembly) lives in the
//! pure, host-tested `mikro_uvc` crate. The transfer machinery (probe/commit
//! control requests, SET_INTERFACE, isochronous / bulk rings) is in
//! `drivers::xhci`. This module holds what sits between the driver and the
//! `camera_*` syscalls:
//!
//! * the **frame store** — three equally sized buffers rotated by swapping
//!   `Vec`s (never copying, never allocating on the poll path): the driver
//!   assembles into its back buffer, a finished frame becomes `front`, and a
//!   reader takes `front` out of the store, copies it to user memory without
//!   holding any lock, and returns it to the free list. The poll path only
//!   ever `try_lock`s the store, so a reader can never stall the timer tick;
//! * the **client** — the one process allowed to stream, and when it last
//!   fetched a frame (the driver stops streaming ~5 s after it goes quiet,
//!   which also covers a client that exited or was killed).
//!
//! Heap buffers are only allocated and freed in process context (syscalls):
//! the timer-tick path may run while the interrupted code holds the heap lock.

use core::sync::atomic::{AtomicBool, AtomicU64, Ordering};

use alloc::vec::Vec;
use spin::Mutex;

pub use mikro_uvc::*;

/// Ticks (100 Hz) without a `camera_frame` call before streaming stops
/// (generous: saving a photo as PNG under emulation takes a while).
pub const CLIENT_TIMEOUT_TICKS: u64 = 500;

static OWNER: AtomicU64 = AtomicU64::new(0);
static LAST_SEEN: AtomicU64 = AtomicU64::new(0);
/// True while frames are being published (set by start, cleared by stop).
static STREAMING: AtomicBool = AtomicBool::new(false);

pub fn owner() -> u64 {
    OWNER.load(Ordering::Acquire)
}
pub fn set_owner(pid: u64, now: u64) {
    LAST_SEEN.store(now, Ordering::Release);
    OWNER.store(pid, Ordering::Release);
}
pub fn clear_owner() {
    OWNER.store(0, Ordering::Release);
}
/// The client fetched (or tried to fetch) a frame.
pub fn touch(now: u64) {
    LAST_SEEN.store(now, Ordering::Release);
}
pub fn last_seen() -> u64 {
    LAST_SEEN.load(Ordering::Acquire)
}
pub fn is_streaming() -> bool {
    STREAMING.load(Ordering::Acquire)
}

pub struct FrameMeta {
    pub format: u32,
    pub width: u32,
    pub height: u32,
    pub timestamp_ms: u64,
}

struct Store {
    front: Option<Vec<u8>>,
    front_len: usize,
    front_seq: u64,
    front_meta: (u32, u32, u32, u64),
    free: [Option<Vec<u8>>; 2],
    /// Buffer size of this stream (0 = no stream).
    cap: usize,
    /// Stream generation: buffers returned from an older stream are dropped.
    gen: u64,
    dropped: u32,
}

static STORE: Mutex<Store> = Mutex::new(Store {
    front: None,
    front_len: 0,
    front_seq: 0,
    front_meta: (0, 0, 0, 0),
    free: [None, None],
    cap: 0,
    gen: 0,
    dropped: 0,
});

/// Process context: set up the store for a stream of `cap`-byte frames and
/// return the driver's back buffer. `None` when out of memory.
pub fn store_begin(cap: usize) -> Option<Vec<u8>> {
    let alloc_buf = || -> Option<Vec<u8>> {
        let mut v = Vec::new();
        v.try_reserve_exact(cap).ok()?;
        v.resize(cap, 0);
        Some(v)
    };
    let back = alloc_buf()?;
    let a = alloc_buf()?;
    let b = alloc_buf()?;
    let old = {
        let mut st = STORE.lock();
        let old = (st.front.take(), st.free[0].take(), st.free[1].take());
        st.front_len = 0;
        st.front_seq = 0;
        st.free = [Some(a), Some(b)];
        st.cap = cap;
        st.gen = st.gen.wrapping_add(1);
        st.dropped = 0;
        old
    };
    drop(old);
    STREAMING.store(true, Ordering::Release);
    Some(back)
}

/// Any context (no heap use): no more frames will be published.
pub fn store_halt() {
    STREAMING.store(false, Ordering::Release);
}

/// Process context: free the store's buffers once no stream is running.
pub fn store_release() {
    if is_streaming() {
        return;
    }
    let old = {
        let mut st = STORE.lock();
        st.cap = 0;
        st.gen = st.gen.wrapping_add(1);
        (st.front.take(), st.free[0].take(), st.free[1].take())
    };
    drop(old);
}

/// Poll path (no heap use, never blocks): hand the completed frame in
/// `back[..len]` to readers and give the driver a fresh back buffer. Returns
/// false (frame dropped, `back` kept) if the store is busy.
pub fn publish(back: &mut Vec<u8>, len: usize, meta: FrameMeta) -> bool {
    if !is_streaming() {
        return false;
    }
    let Some(mut st) = STORE.try_lock() else { return false };
    if st.cap == 0 || back.len() != st.cap {
        return false;
    }
    let repl = match st.free[0].take().or_else(|| st.free[1].take()) {
        Some(b) => {
            // The previous front (if any) was never read: recycle it.
            if let Some(old) = st.front.take() {
                if st.free[0].is_none() {
                    st.free[0] = Some(old);
                } else {
                    st.free[1] = Some(old);
                }
            }
            b
        }
        None => match st.front.take() {
            Some(b) => b,
            None => {
                st.dropped = st.dropped.saturating_add(1);
                return false;
            }
        },
    };
    let done = core::mem::replace(back, repl);
    st.front = Some(done);
    st.front_len = len.min(st.cap);
    st.front_seq += 1;
    st.front_meta = (meta.format, meta.width, meta.height, meta.timestamp_ms);
    true
}

/// A frame taken out of the store by a reader; give it back with [`give_back`].
pub struct Taken {
    pub buf: Vec<u8>,
    pub len: usize,
    pub seq: u64,
    pub format: u32,
    pub width: u32,
    pub height: u32,
    pub timestamp_ms: u64,
    pub dropped: u32,
    gen: u64,
}

/// Size, sequence and format of the newest frame (without taking it).
pub fn peek() -> (usize, u64, u32, u32, u32, u32) {
    let st = STORE.lock();
    let (f, w, h, _) = st.front_meta;
    (if st.front.is_some() { st.front_len } else { 0 }, st.front_seq, f, w, h, st.dropped)
}

/// Process context: take the newest frame if it is newer than `after_seq`.
pub fn take_newer(after_seq: u64) -> Option<Taken> {
    let mut st = STORE.lock();
    if st.front_seq <= after_seq {
        return None;
    }
    let buf = st.front.take()?;
    let (format, width, height, timestamp_ms) = st.front_meta;
    Some(Taken { buf, len: st.front_len, seq: st.front_seq, format, width, height, timestamp_ms, dropped: st.dropped, gen: st.gen })
}

/// Return a taken buffer (dropped if the stream it belonged to is over).
pub fn give_back(t: Taken) {
    let stale = {
        let mut st = STORE.lock();
        if st.gen == t.gen && st.cap == t.buf.len() {
            if st.free[0].is_none() {
                st.free[0] = Some(t.buf);
                None
            } else if st.free[1].is_none() {
                st.free[1] = Some(t.buf);
                None
            } else {
                Some(t.buf)
            }
        } else {
            Some(t.buf)
        }
    };
    drop(stale);
}

/// Count a frame the driver dropped (corrupt / overrun). Poll path.
pub fn note_dropped() {
    if let Some(mut st) = STORE.try_lock() {
        st.dropped = st.dropped.saturating_add(1);
    }
}

/// Sequence number of the last frame delivered to the client.
static DELIVERED: AtomicU64 = AtomicU64::new(0);
pub fn delivered() -> u64 {
    DELIVERED.load(Ordering::Acquire)
}
pub fn set_delivered(seq: u64) {
    DELIVERED.store(seq, Ordering::Release);
}
