//! `mikro-image` — image codecs for MikroOS. Each decoder produces a common
//! [`Image`] (an `0xAARRGGBB` pixel buffer) that the GUI `Canvas` can alpha-blit.
//!
//! Decoders: PNG (all colour types/depths, tRNS, Adam7), JPEG (baseline +
//! progressive, restart markers, any subsampling, EXIF orientation), GIF
//! (animated, streamed or all frames), BMP, ICO, SVG (minimal). `decode()`
//! sniffs the signature and dispatches. All of them treat input as hostile:
//! bounds-checked, size-capped, and they return `Err` rather than panic.
//!
//! Encoders: [`png::encode`] (DEFLATE via [`deflate`]), [`jpeg::encode`],
//! [`bmp::encode`]. Plus [`scale`], a quality resampler, and
//! [`decode_thumbnail`], which decodes JPEGs at a reduced DCT scale.
//!
//! Pure `#![no_std]` + `alloc` and integer-only (the GUI target has no SSE):
//! every codec works on byte slices and heap buffers, with no dependency on
//! the kernel, syscalls, or the renderer.

#![no_std]
#![allow(dead_code)]

extern crate alloc;

use alloc::vec::Vec;

pub mod bmp;
pub mod deflate;
pub mod gif;
pub mod ico;
pub mod inflate;
pub mod png;
pub mod jpeg;
pub mod svg;
mod scale;

pub use scale::scale;

/// A decoded image: `w*h` pixels in `0xAARRGGBB` (straight alpha).
#[derive(Clone)]
pub struct Image {
    pub w: u32,
    pub h: u32,
    pub px: Vec<u32>,
}

impl Image {
    pub fn new(w: u32, h: u32) -> Self {
        Image { w, h, px: alloc::vec![0u32; (w as usize) * (h as usize)] }
    }
    #[inline]
    pub fn set(&mut self, x: u32, y: u32, argb: u32) {
        if x < self.w && y < self.h {
            self.px[(y * self.w + x) as usize] = argb;
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ImageError {
    BadSignature,
    Truncated,
    Unsupported,
    Corrupt,
}

/// Decode an image, sniffing the format by its signature/magic.
pub fn decode(bytes: &[u8]) -> Result<Image, ImageError> {
    if bytes.len() >= 8 && &bytes[..8] == b"\x89PNG\r\n\x1a\n" {
        png::decode(bytes)
    } else if bytes.len() >= 2 && &bytes[..2] == b"BM" {
        bmp::decode(bytes)
    } else if bytes.len() >= 4 && bytes[0] == 0 && bytes[1] == 0 && bytes[2] == 1 && bytes[3] == 0 {
        ico::decode(bytes)
    } else if bytes.len() >= 3 && bytes[0] == 0xFF && bytes[1] == 0xD8 && bytes[2] == 0xFF {
        jpeg::decode(bytes)
    } else if bytes.len() >= 6 && (&bytes[..6] == b"GIF87a" || &bytes[..6] == b"GIF89a") {
        gif::decode(bytes)
    } else if looks_like_svg(bytes) {
        svg::decode(bytes)
    } else {
        Err(ImageError::BadSignature)
    }
}

/// Decode an image for display at (at least) `min_w`×`min_h` — a thumbnail
/// source. JPEGs decode at a reduced DCT scale ([`jpeg::decode_scaled`]),
/// which is several times faster than a full decode; every other format
/// decodes normally. The result is not resized to the requested size: it is
/// at least that big when the source is (callers still `scale` / crop it).
pub fn decode_thumbnail(bytes: &[u8], min_w: u32, min_h: u32) -> Result<Image, ImageError> {
    if bytes.len() >= 3 && bytes[0] == 0xFF && bytes[1] == 0xD8 && bytes[2] == 0xFF {
        jpeg::decode_scaled(bytes, min_w, min_h)
    } else {
        decode(bytes)
    }
}

fn looks_like_svg(bytes: &[u8]) -> bool {
    // Scan the first ~256 bytes for "<svg" (allow a leading XML/BOM/whitespace).
    let n = bytes.len().min(256);
    let mut i = 0;
    while i + 4 <= n {
        if &bytes[i..i + 4] == b"<svg" {
            return true;
        }
        i += 1;
    }
    false
}
