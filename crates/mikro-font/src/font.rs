//! Font subsystem for the GUI toolkit.
//!
//! Two layers:
//!  * A compact built-in 8×8 bitmap ([`glyph`]) — always available, no asset
//!    needed. Each glyph is 8 rows; bit 7 (0x80) is the leftmost pixel.
//!  * A [`Font`] loader for higher-resolution glyphs from the standard PC Screen
//!    Font formats (PSF1 / PSF2), so a real console font can be dropped into the
//!    canvas with [`crate::canvas::Canvas::set_font`].
//!
//! Both feed the same anti-aliased rasterizer in `canvas.rs`, which samples the
//! 1-bit glyph bitmap with bilinear coverage so text no longer looks blocky.

#![allow(dead_code)]

use alloc::vec::Vec;

const BLANK: [u8; 8] = [0; 8];

/// Errors from [`Font::load`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FontError {
    BadMagic,
    Truncated,
    Unsupported,
}

/// A loaded bitmap font: `glyph_count` glyphs of `width`×`height` 1-bit pixels,
/// each row padded to `bytes_per_row`. Codepoints map to glyph indices either by
/// identity (ASCII) or through an optional unicode table.
pub struct Font {
    pub width: u32,
    pub height: u32,
    pub bytes_per_row: u32,
    glyph_count: u32,
    data: Vec<u8>,        // glyph_count * bytes_per_row * height
    map: Vec<(u32, u32)>, // sorted (codepoint, glyph index); empty = identity
}

impl Font {
    pub fn glyph_count(&self) -> u32 {
        self.glyph_count
    }

    /// Glyph index for a codepoint, if present.
    pub fn index_of(&self, cp: u32) -> Option<u32> {
        if self.map.is_empty() {
            if cp < self.glyph_count { Some(cp) } else { None }
        } else {
            let (mut lo, mut hi) = (0usize, self.map.len());
            while lo < hi {
                let mid = (lo + hi) / 2;
                let (k, v) = self.map[mid];
                if k == cp {
                    return Some(v);
                } else if k < cp {
                    lo = mid + 1;
                } else {
                    hi = mid;
                }
            }
            None
        }
    }

    /// Is pixel (x, y) of glyph `gi` set?
    #[inline]
    pub fn bit(&self, gi: u32, x: u32, y: u32) -> bool {
        if x >= self.width || y >= self.height {
            return false;
        }
        let off = (gi * self.bytes_per_row * self.height + y * self.bytes_per_row + x / 8) as usize;
        match self.data.get(off) {
            Some(b) => (b >> (7 - (x % 8))) & 1 == 1,
            None => false,
        }
    }

    /// Auto-detect and load a PSF1 or PSF2 font from `bytes`.
    pub fn load(bytes: &[u8]) -> Result<Font, FontError> {
        if bytes.len() >= 4 && bytes[0] == 0x72 && bytes[1] == 0xb5 && bytes[2] == 0x4a && bytes[3] == 0x86 {
            Self::load_psf2(bytes)
        } else if bytes.len() >= 2 && bytes[0] == 0x36 && bytes[1] == 0x04 {
            Self::load_psf1(bytes)
        } else {
            Err(FontError::BadMagic)
        }
    }

    /// PSF1: 4-byte header (magic, mode, charsize). Width is always 8.
    fn load_psf1(b: &[u8]) -> Result<Font, FontError> {
        if b.len() < 4 {
            return Err(FontError::Truncated);
        }
        let mode = b[2];
        let charsize = b[3] as u32; // == height
        if charsize == 0 {
            return Err(FontError::Unsupported);
        }
        let count = if mode & 0x01 != 0 { 512 } else { 256 };
        let end = 4 + (count * charsize) as usize;
        if b.len() < end {
            return Err(FontError::Truncated);
        }
        Ok(Font {
            width: 8,
            height: charsize,
            bytes_per_row: 1,
            glyph_count: count,
            data: b[4..end].to_vec(),
            map: Vec::new(),
        })
    }

    /// PSF2: 32-byte header. Honors arbitrary width/height; unicode table (if any)
    /// is ignored — index-by-codepoint identity covers ASCII UI text.
    fn load_psf2(b: &[u8]) -> Result<Font, FontError> {
        if b.len() < 32 {
            return Err(FontError::Truncated);
        }
        let rd = |o: usize| u32::from_le_bytes([b[o], b[o + 1], b[o + 2], b[o + 3]]);
        let headersize = rd(8) as usize;
        let length = rd(16);
        let charsize = rd(20);
        let height = rd(24);
        let width = rd(28);
        if charsize == 0 || height == 0 || width == 0 || headersize > b.len() {
            return Err(FontError::Unsupported);
        }
        let bytes_per_row = (width + 7) / 8;
        let end = headersize + (length * charsize) as usize;
        if b.len() < end {
            return Err(FontError::Truncated);
        }
        Ok(Font {
            width,
            height,
            bytes_per_row,
            glyph_count: length,
            data: b[headersize..end].to_vec(),
            map: Vec::new(),
        })
    }
}

/// Look up the 8×8 glyph for `c` (returns blank for unsupported chars).
pub fn glyph(c: u8) -> [u8; 8] {
    match c {
        b' ' => BLANK,
        // ── lowercase a–z ──
        b'a' => [0x00, 0x00, 0x3C, 0x06, 0x3E, 0x66, 0x3E, 0x00],
        b'b' => [0x60, 0x60, 0x7C, 0x66, 0x66, 0x66, 0x7C, 0x00],
        b'c' => [0x00, 0x00, 0x3C, 0x66, 0x60, 0x66, 0x3C, 0x00],
        b'd' => [0x06, 0x06, 0x3E, 0x66, 0x66, 0x66, 0x3E, 0x00],
        b'e' => [0x00, 0x00, 0x3C, 0x66, 0x7E, 0x60, 0x3C, 0x00],
        b'f' => [0x1C, 0x30, 0x7C, 0x30, 0x30, 0x30, 0x30, 0x00],
        b'g' => [0x00, 0x00, 0x3E, 0x66, 0x66, 0x3E, 0x06, 0x7C],
        b'h' => [0x60, 0x60, 0x7C, 0x66, 0x66, 0x66, 0x66, 0x00],
        b'i' => [0x18, 0x00, 0x38, 0x18, 0x18, 0x18, 0x3C, 0x00],
        b'j' => [0x0C, 0x00, 0x1C, 0x0C, 0x0C, 0x0C, 0x6C, 0x38],
        b'k' => [0x60, 0x60, 0x66, 0x6C, 0x78, 0x6C, 0x66, 0x00],
        b'l' => [0x38, 0x18, 0x18, 0x18, 0x18, 0x18, 0x3C, 0x00],
        b'm' => [0x00, 0x00, 0x66, 0x7F, 0x7F, 0x6B, 0x63, 0x00],
        b'n' => [0x00, 0x00, 0x7C, 0x66, 0x66, 0x66, 0x66, 0x00],
        b'o' => [0x00, 0x00, 0x3C, 0x66, 0x66, 0x66, 0x3C, 0x00],
        b'p' => [0x00, 0x00, 0x7C, 0x66, 0x66, 0x7C, 0x60, 0x60],
        b'q' => [0x00, 0x00, 0x3E, 0x66, 0x66, 0x3E, 0x06, 0x06],
        b'r' => [0x00, 0x00, 0x7C, 0x66, 0x60, 0x60, 0x60, 0x00],
        b's' => [0x00, 0x00, 0x3E, 0x60, 0x3C, 0x06, 0x7C, 0x00],
        b't' => [0x30, 0x30, 0x7C, 0x30, 0x30, 0x36, 0x1C, 0x00],
        b'u' => [0x00, 0x00, 0x66, 0x66, 0x66, 0x66, 0x3E, 0x00],
        b'v' => [0x00, 0x00, 0x66, 0x66, 0x66, 0x3C, 0x18, 0x00],
        b'w' => [0x00, 0x00, 0x63, 0x6B, 0x7F, 0x7F, 0x36, 0x00],
        b'x' => [0x00, 0x00, 0x66, 0x3C, 0x18, 0x3C, 0x66, 0x00],
        b'y' => [0x00, 0x00, 0x66, 0x66, 0x66, 0x3E, 0x06, 0x7C],
        b'z' => [0x00, 0x00, 0x7E, 0x0C, 0x18, 0x30, 0x7E, 0x00],
        b'A' => [0x18, 0x3C, 0x66, 0x66, 0x7E, 0x66, 0x66, 0x00],
        b'B' => [0x7C, 0x66, 0x66, 0x7C, 0x66, 0x66, 0x7C, 0x00],
        b'C' => [0x3C, 0x66, 0x60, 0x60, 0x60, 0x66, 0x3C, 0x00],
        b'D' => [0x78, 0x6C, 0x66, 0x66, 0x66, 0x6C, 0x78, 0x00],
        b'E' => [0x7E, 0x60, 0x60, 0x7C, 0x60, 0x60, 0x7E, 0x00],
        b'F' => [0x7E, 0x60, 0x60, 0x7C, 0x60, 0x60, 0x60, 0x00],
        b'G' => [0x3C, 0x66, 0x60, 0x6E, 0x66, 0x66, 0x3E, 0x00],
        b'H' => [0x66, 0x66, 0x66, 0x7E, 0x66, 0x66, 0x66, 0x00],
        b'I' => [0x3C, 0x18, 0x18, 0x18, 0x18, 0x18, 0x3C, 0x00],
        b'J' => [0x1E, 0x0C, 0x0C, 0x0C, 0x0C, 0x6C, 0x38, 0x00],
        b'K' => [0x66, 0x6C, 0x78, 0x70, 0x78, 0x6C, 0x66, 0x00],
        b'L' => [0x60, 0x60, 0x60, 0x60, 0x60, 0x60, 0x7E, 0x00],
        b'M' => [0x63, 0x77, 0x7F, 0x6B, 0x63, 0x63, 0x63, 0x00],
        b'N' => [0x66, 0x76, 0x7E, 0x7E, 0x6E, 0x66, 0x66, 0x00],
        b'O' => [0x3C, 0x66, 0x66, 0x66, 0x66, 0x66, 0x3C, 0x00],
        b'P' => [0x7C, 0x66, 0x66, 0x7C, 0x60, 0x60, 0x60, 0x00],
        b'Q' => [0x3C, 0x66, 0x66, 0x66, 0x6E, 0x6C, 0x36, 0x00],
        b'R' => [0x7C, 0x66, 0x66, 0x7C, 0x78, 0x6C, 0x66, 0x00],
        b'S' => [0x3C, 0x66, 0x60, 0x3C, 0x06, 0x66, 0x3C, 0x00],
        b'T' => [0x7E, 0x18, 0x18, 0x18, 0x18, 0x18, 0x18, 0x00],
        b'U' => [0x66, 0x66, 0x66, 0x66, 0x66, 0x66, 0x3C, 0x00],
        b'V' => [0x66, 0x66, 0x66, 0x66, 0x66, 0x3C, 0x18, 0x00],
        b'W' => [0x63, 0x63, 0x63, 0x6B, 0x7F, 0x77, 0x63, 0x00],
        b'X' => [0x66, 0x66, 0x3C, 0x18, 0x3C, 0x66, 0x66, 0x00],
        b'Y' => [0x66, 0x66, 0x66, 0x3C, 0x18, 0x18, 0x18, 0x00],
        b'Z' => [0x7E, 0x06, 0x0C, 0x18, 0x30, 0x60, 0x7E, 0x00],
        b'0' => [0x3C, 0x66, 0x6E, 0x76, 0x66, 0x66, 0x3C, 0x00],
        b'1' => [0x18, 0x38, 0x18, 0x18, 0x18, 0x18, 0x7E, 0x00],
        b'2' => [0x3C, 0x66, 0x06, 0x0C, 0x18, 0x30, 0x7E, 0x00],
        b'3' => [0x3C, 0x66, 0x06, 0x1C, 0x06, 0x66, 0x3C, 0x00],
        b'4' => [0x0C, 0x1C, 0x3C, 0x6C, 0x7E, 0x0C, 0x0C, 0x00],
        b'5' => [0x7E, 0x60, 0x7C, 0x06, 0x06, 0x66, 0x3C, 0x00],
        b'6' => [0x1C, 0x30, 0x60, 0x7C, 0x66, 0x66, 0x3C, 0x00],
        b'7' => [0x7E, 0x06, 0x0C, 0x18, 0x30, 0x30, 0x30, 0x00],
        b'8' => [0x3C, 0x66, 0x66, 0x3C, 0x66, 0x66, 0x3C, 0x00],
        b'9' => [0x3C, 0x66, 0x66, 0x3E, 0x06, 0x0C, 0x38, 0x00],
        b':' => [0x00, 0x18, 0x18, 0x00, 0x00, 0x18, 0x18, 0x00],
        b'.' => [0x00, 0x00, 0x00, 0x00, 0x00, 0x18, 0x18, 0x00],
        b'-' => [0x00, 0x00, 0x00, 0x7E, 0x00, 0x00, 0x00, 0x00],
        b'/' => [0x06, 0x0C, 0x18, 0x18, 0x30, 0x60, 0x60, 0x00],
        b'!' => [0x18, 0x18, 0x18, 0x18, 0x18, 0x00, 0x18, 0x00],
        b'>' => [0x60, 0x30, 0x18, 0x0C, 0x18, 0x30, 0x60, 0x00],
        b'_' => [0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x7E],
        b'(' => [0x0C, 0x18, 0x30, 0x30, 0x30, 0x18, 0x0C, 0x00],
        b')' => [0x30, 0x18, 0x0C, 0x0C, 0x0C, 0x18, 0x30, 0x00],
        b'%' => [0x62, 0x66, 0x0C, 0x18, 0x30, 0x66, 0x46, 0x00],
        b'+' => [0x00, 0x18, 0x18, 0x7E, 0x18, 0x18, 0x00, 0x00],
        b',' => [0x00, 0x00, 0x00, 0x00, 0x18, 0x18, 0x30, 0x00],
        _ => BLANK,
    }
}

/// Upscale an 8×8 glyph to a 16×16 bitmap using the EPX / Scale2x rule, which
/// smooths diagonal edges instead of just doubling pixels. The result (16 rows ×
/// 2 bytes) feeds the anti-aliased rasterizer, so the built-in font renders with
/// markedly cleaner letterforms than a plain nearest-neighbour 2× scale.
pub fn epx16(g: &[u8; 8]) -> [u8; 32] {
    let px = |x: i32, y: i32| -> bool {
        let (x, y) = (x.clamp(0, 7) as usize, y.clamp(0, 7) as usize);
        (g[y] >> (7 - x)) & 1 == 1
    };
    let mut out = [0u8; 32];
    let mut set = |x: i32, y: i32, on: bool| {
        if on {
            let b = (y as usize) * 2 + (x as usize) / 8;
            out[b] |= 1 << (7 - (x as usize % 8));
        }
    };
    for y in 0..8i32 {
        for x in 0..8i32 {
            let p = px(x, y);
            let a = px(x, y - 1); // up
            let b = px(x + 1, y); // right
            let c = px(x - 1, y); // left
            let d = px(x, y + 1); // down
            let (mut e0, mut e1, mut e2, mut e3) = (p, p, p, p);
            if c == a && c != d && a != b {
                e0 = a;
            }
            if a == b && a != c && b != d {
                e1 = b;
            }
            if d == c && d != b && c != a {
                e2 = c;
            }
            if b == d && b != a && d != c {
                e3 = d;
            }
            set(2 * x, 2 * y, e0);
            set(2 * x + 1, 2 * y, e1);
            set(2 * x, 2 * y + 1, e2);
            set(2 * x + 1, 2 * y + 1, e3);
        }
    }
    out
}

/// Second EPX pass: upscale a 16×16 glyph (`s`, 2 bytes/row) to a 32×32 bitmap
/// (4 bytes/row). Chaining `epx16` → `epx32` yields a 4× smoothed source whose
/// curves read far cleaner once the AA rasterizer downsamples it to UI sizes.
pub fn epx32(s: &[u8; 32]) -> [u8; 128] {
    let px = |x: i32, y: i32| -> bool {
        let (x, y) = (x.clamp(0, 15) as usize, y.clamp(0, 15) as usize);
        (s[y * 2 + x / 8] >> (7 - (x % 8))) & 1 == 1
    };
    let mut out = [0u8; 128];
    let mut set = |x: i32, y: i32, on: bool| {
        if on {
            let b = (y as usize) * 4 + (x as usize) / 8;
            out[b] |= 1 << (7 - (x as usize % 8));
        }
    };
    for y in 0..16i32 {
        for x in 0..16i32 {
            let p = px(x, y);
            let a = px(x, y - 1);
            let b = px(x + 1, y);
            let c = px(x - 1, y);
            let d = px(x, y + 1);
            let (mut e0, mut e1, mut e2, mut e3) = (p, p, p, p);
            if c == a && c != d && a != b {
                e0 = a;
            }
            if a == b && a != c && b != d {
                e1 = b;
            }
            if d == c && d != b && c != a {
                e2 = c;
            }
            if b == d && b != a && d != c {
                e3 = d;
            }
            set(2 * x, 2 * y, e0);
            set(2 * x + 1, 2 * y, e1);
            set(2 * x, 2 * y + 1, e2);
            set(2 * x + 1, 2 * y + 1, e3);
        }
    }
    out
}
