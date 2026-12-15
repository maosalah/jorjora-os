//! ICO / CUR decoder — picks the largest entry; supports embedded PNG and
//! BITMAPINFOHEADER DIB entries (32-bit BGRA, 24-bit, or 1/4/8-bit palette,
//! with the 1-bit AND transparency mask). Bounds-checked throughout.

use super::png;
use super::{Image, ImageError};

#[inline]
fn u16le(b: &[u8], o: usize) -> Option<u16> {
    Some(u16::from_le_bytes([*b.get(o)?, *b.get(o + 1)?]))
}
#[inline]
fn u32le(b: &[u8], o: usize) -> Option<u32> {
    Some(u32::from_le_bytes([*b.get(o)?, *b.get(o + 1)?, *b.get(o + 2)?, *b.get(o + 3)?]))
}

pub fn decode(b: &[u8]) -> Result<Image, ImageError> {
    let t = ImageError::Truncated;
    if b.len() < 6 || u16le(b, 0) != Some(0) || !matches!(u16le(b, 2), Some(1 | 2)) {
        return Err(ImageError::BadSignature);
    }
    let count = u16le(b, 4).ok_or(t)? as usize;
    if count == 0 || 6 + count * 16 > b.len() {
        return Err(ImageError::Corrupt);
    }
    // Pick the entry with the largest pixel area (0 means 256), preferring
    // deeper colour on ties.
    let mut best = 0usize;
    let mut best_key = (0u32, 0u16);
    for i in 0..count {
        let e = 6 + i * 16;
        let wv = if b[e] == 0 { 256 } else { b[e] as u32 };
        let hv = if b[e + 1] == 0 { 256 } else { b[e + 1] as u32 };
        let key = (wv * hv, u16le(b, e + 6).unwrap_or(0));
        if key >= best_key {
            best_key = key;
            best = i;
        }
    }
    let e = 6 + best * 16;
    let size = u32le(b, e + 8).ok_or(t)? as usize;
    let off = u32le(b, e + 12).ok_or(t)? as usize;
    let img_bytes = b.get(off..off.checked_add(size).ok_or(ImageError::Corrupt)?).ok_or(t)?;

    if img_bytes.len() >= 8 && &img_bytes[..8] == b"\x89PNG\r\n\x1a\n" {
        return png::decode(img_bytes);
    }
    decode_dib(img_bytes)
}

/// Decode a DIB icon image: BITMAPINFOHEADER with a doubled height (XOR colour
/// rows + AND transparency mask), bottom-up.
fn decode_dib(d: &[u8]) -> Result<Image, ImageError> {
    let t = ImageError::Truncated;
    let hdr = u32le(d, 0).ok_or(t)? as usize;
    if hdr < 40 {
        return Err(ImageError::Unsupported);
    }
    let w = u32le(d, 4).ok_or(t)? as i32;
    let h2 = u32le(d, 8).ok_or(t)? as i32; // doubled height
    let bpp = u16le(d, 14).ok_or(t)? as usize;
    if w <= 0 || w > 1024 || h2 <= 1 || h2 > 2048 {
        return Err(ImageError::Corrupt);
    }
    let (w, h) = (w as usize, (h2 / 2) as usize);
    if !matches!(bpp, 1 | 4 | 8 | 24 | 32) {
        return Err(ImageError::Unsupported);
    }
    let mut palette = [0u32; 256];
    let mut color_off = hdr;
    if bpp <= 8 {
        let declared = u32le(d, 32).ok_or(t)? as usize;
        let n = if declared == 0 || declared > 256 { 1 << bpp } else { declared };
        for (i, p) in palette.iter_mut().enumerate().take(n) {
            let o = hdr + i * 4;
            let c = d.get(o..o + 3).ok_or(t)?;
            *p = 0xff00_0000 | (c[2] as u32) << 16 | (c[1] as u32) << 8 | c[0] as u32;
        }
        color_off += n * 4;
    }
    let color_stride = ((w * bpp + 31) / 32) * 4;
    let mask_stride = ((w + 31) / 32) * 4; // 1bpp, 4-byte aligned
    let mask_off = color_off + color_stride * h;
    if mask_off > d.len() {
        return Err(t);
    }
    let have_mask = mask_off + mask_stride * h <= d.len();

    let mut img = Image::new(w as u32, h as u32);
    let mut any_alpha = false;
    for row in 0..h {
        let src_y = h - 1 - row; // bottom-up
        let crow = &d[color_off + src_y * color_stride..][..color_stride];
        for x in 0..w {
            let mut px = match bpp {
                32 | 24 => {
                    let p = &crow[x * (bpp / 8)..];
                    let a = if bpp == 32 { p[3] as u32 } else { 0xff };
                    if bpp == 32 && a != 0 {
                        any_alpha = true;
                    }
                    a << 24 | (p[2] as u32) << 16 | (p[1] as u32) << 8 | p[0] as u32
                }
                _ => {
                    let bit = x * bpp;
                    let idx = (crow[bit / 8] >> (8 - bpp - bit % 8)) as usize & ((1 << bpp) - 1);
                    palette[idx]
                }
            };
            if have_mask {
                let m = d[mask_off + src_y * mask_stride + x / 8];
                if (m >> (7 - (x % 8))) & 1 == 1 {
                    px &= 0x00ff_ffff;
                }
            }
            img.px[row * w + x] = px;
        }
    }
    // 32-bit icons with an all-zero alpha channel rely on the AND mask alone.
    if bpp == 32 && !any_alpha {
        for (i, p) in img.px.iter_mut().enumerate() {
            let (row, x) = (i / w, i % w);
            let masked = have_mask && {
                let m = d[mask_off + (h - 1 - row) * mask_stride + x / 8];
                (m >> (7 - (x % 8))) & 1 == 1
            };
            if !masked {
                *p |= 0xff00_0000;
            }
        }
    }
    Ok(img)
}
