//! The clipboard's pure state machine: one *typed* current clip (text or a
//! PNG image), a text history ring and a change serial.
//!
//! Depends only on `alloc`, so the host test-suite compiles it verbatim
//! (`tests/gui-host/tests/clipboard_state.rs`). The kernel wraps one instance
//! in a lock (`super::CLIPBOARD`).
//!
//! Rules:
//! * There is exactly one current clip. Copying text drops the current image;
//!   copying an image moves the current text to the history (like any
//!   replaced text clip) and makes the image current.
//! * The history ring holds TEXT only (distinct entries, most recent first);
//!   an image that is replaced is simply dropped — an image clip can be
//!   megabytes, and the clipboard manager lists text.
//! * Every change bumps `serial`, so a viewer can cache what it decoded.

use alloc::collections::VecDeque;
use alloc::sync::Arc;
use alloc::vec::Vec;

/// Max bytes kept for a single text clip (longer copies are truncated).
pub const MAX_CLIP: usize = 8 * 1024;
/// Largest PNG accepted as an image clip.
pub const MAX_IMAGE: usize = 16 * 1024 * 1024;
/// How many previous text clips the history ring keeps.
pub const MAX_HISTORY: usize = 16;

/// Clip formats (`mikro_abi::CLIP_FMT_*`).
pub const FMT_NONE: u32 = 0;
pub const FMT_TEXT: u32 = 1;
pub const FMT_IMAGE: u32 = 2;

/// Why an image clip was refused.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ImageError {
    /// Not a PNG (bad signature / IHDR) or a zero / absurd size.
    NotPng,
    /// Larger than [`MAX_IMAGE`].
    TooBig,
}

/// A PNG image clip. Shared (`Arc`) so a reader can copy it out without
/// holding the clipboard lock.
#[derive(Clone)]
pub struct ImageClip {
    pub png: Arc<Vec<u8>>,
    pub w: u32,
    pub h: u32,
}

pub struct ClipState {
    text: Vec<u8>,
    image: Option<ImageClip>,
    history: VecDeque<Vec<u8>>, // most-recent first; excludes the current text
    serial: u64,
}

/// The pixel size from a PNG's signature + IHDR chunk, if `b` looks like a
/// PNG (both sides 1..=65535).
pub fn png_dims(b: &[u8]) -> Option<(u32, u32)> {
    const SIG: [u8; 8] = [0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A];
    if b.len() < 33 || b[..8] != SIG || &b[12..16] != b"IHDR" {
        return None;
    }
    let be = |o: usize| u32::from_be_bytes([b[o], b[o + 1], b[o + 2], b[o + 3]]);
    if be(8) != 13 {
        return None;
    }
    let (w, h) = (be(16), be(20));
    if w == 0 || h == 0 || w > 65535 || h > 65535 {
        return None;
    }
    Some((w, h))
}

impl ClipState {
    pub const fn new() -> ClipState {
        ClipState { text: Vec::new(), image: None, history: VecDeque::new(), serial: 0 }
    }

    /// Archive the current text (if any) at the front of the history.
    fn archive_text(&mut self) {
        if self.text.is_empty() {
            return;
        }
        let prev = core::mem::take(&mut self.text);
        self.history.retain(|e| *e != prev);
        self.history.push_front(prev);
        while self.history.len() > MAX_HISTORY {
            self.history.pop_back();
        }
    }

    /// Replace the current clip with text (truncated to [`MAX_CLIP`]). The
    /// previous text clip goes to the history; a current image is dropped.
    /// Empty `bytes` clears the clipboard (text and image) without recording.
    pub fn set_text(&mut self, bytes: &[u8]) {
        let clip: Vec<u8> = bytes.iter().take(MAX_CLIP).copied().collect();
        if clip.is_empty() {
            if !self.text.is_empty() || self.image.is_some() {
                self.text.clear();
                self.image = None;
                self.serial += 1;
            }
            return;
        }
        if self.image.is_none() && clip == self.text {
            return; // re-copying the same text changes nothing
        }
        self.image = None;
        self.archive_text();
        // Promoting an old entry: lift it out of the history.
        self.history.retain(|e| *e != clip);
        self.text = clip;
        self.serial += 1;
    }

    /// Forget the current clip and the whole history (session end).
    pub fn clear_all(&mut self) {
        if !self.text.is_empty() || self.image.is_some() || !self.history.is_empty() {
            self.text.clear();
            self.image = None;
            self.history.clear();
            self.serial += 1;
        }
    }

    /// Make a PNG the current clip. The current text moves to the history.
    pub fn set_image(&mut self, png: Vec<u8>) -> Result<(u32, u32), ImageError> {
        if png.len() > MAX_IMAGE {
            return Err(ImageError::TooBig);
        }
        let (w, h) = png_dims(&png).ok_or(ImageError::NotPng)?;
        self.archive_text();
        self.image = Some(ImageClip { png: Arc::new(png), w, h });
        self.serial += 1;
        Ok((w, h))
    }

    /// The current clip's format (`FMT_*`).
    pub fn format(&self) -> u32 {
        if self.image.is_some() {
            FMT_IMAGE
        } else if !self.text.is_empty() {
            FMT_TEXT
        } else {
            FMT_NONE
        }
    }

    /// The current TEXT clip (empty while an image is current).
    pub fn text(&self) -> &[u8] {
        &self.text
    }

    /// The current image clip, if the current clip is an image.
    pub fn image(&self) -> Option<&ImageClip> {
        self.image.as_ref()
    }

    /// Byte length of the current clip (text bytes or PNG bytes).
    pub fn len(&self) -> usize {
        match &self.image {
            Some(i) => i.png.len(),
            None => self.text.len(),
        }
    }

    /// Bumped on every change of the current clip.
    pub fn serial(&self) -> u64 {
        self.serial
    }

    pub fn hist_count(&self) -> usize {
        self.history.len()
    }

    pub fn hist_get(&self, idx: usize) -> Option<&Vec<u8>> {
        self.history.get(idx)
    }
}
