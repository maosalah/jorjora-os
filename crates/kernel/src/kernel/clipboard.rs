//! Global clipboard: a session-wide copy/paste buffer plus a small history ring.
//!
//! GUI apps (and the kernel shell, in principle) share one clipboard so text
//! copied in one process can be pasted in another. `set` replaces the current
//! clip and pushes the previous one onto a bounded history; a clipboard-manager
//! UI reads the history (`hist_*`) and can re-`set` an old entry to promote it.
//!
//! The current clip is *typed*: text (`set` / `get`, unchanged API) or a PNG
//! image (`set_image` / `image`, used by screenshots and image editors). There
//! is one current clip — copying text drops the image and vice versa. The
//! rules live in the pure [`state`] module (host-tested).
//!
//! State is small, read-mostly, and session-global — like the service registry —
//! so it lives in the kernel behind one lock rather than in an async service.

pub mod state;

use alloc::sync::Arc;
use alloc::vec::Vec;
use spin::Mutex;

pub use state::{ImageError, MAX_CLIP, MAX_IMAGE};

static CLIPBOARD: Mutex<state::ClipState> = Mutex::new(state::ClipState::new());

/// Replace the current clip with text. The previous non-empty text clip is
/// pushed to the front of the history (de-duplicated), and the history is
/// capped. An empty `bytes` clears the clipboard without recording.
pub fn set(bytes: &[u8]) {
    CLIPBOARD.lock().set_text(bytes);
}

/// Drop the current clip and the history, so nothing copied in one session
/// (passwords included) is readable by the next.
pub fn clear_all() {
    CLIPBOARD.lock().clear_all();
}

/// The current text clip's bytes (a clone; empty while an image is current).
pub fn get() -> Vec<u8> {
    CLIPBOARD.lock().text().to_vec()
}

/// Make the PNG `png` the current clip; returns its pixel size.
pub fn set_image(png: Vec<u8>) -> Result<(u32, u32), ImageError> {
    CLIPBOARD.lock().set_image(png)
}

/// The current image clip's PNG bytes (shared, so the caller copies it out
/// without holding the lock), if the current clip is an image.
pub fn image() -> Option<Arc<Vec<u8>>> {
    CLIPBOARD.lock().image().map(|i| i.png.clone())
}

/// (format, byte length, width, height, serial) of the current clip.
pub fn info() -> (u32, usize, u32, u32, u64) {
    let cb = CLIPBOARD.lock();
    let (w, h) = cb.image().map_or((0, 0), |i| (i.w, i.h));
    (cb.format(), cb.len(), w, h, cb.serial())
}

/// Number of history entries (not counting the current clip).
pub fn hist_count() -> usize {
    CLIPBOARD.lock().hist_count()
}

/// History entry `idx` (0 = most recent), or `None` if out of range.
pub fn hist_get(idx: usize) -> Option<Vec<u8>> {
    CLIPBOARD.lock().hist_get(idx).cloned()
}
