//! BMP decoder + encoder. Decodes OS/2 core and Windows V3–V5 headers: 1/4/8-bit
//! palette (incl. RLE4/RLE8), 16/32-bit (BI_RGB or BITFIELDS masks), 24-bit,
//! top-down or bottom-up. Encodes 24-bit (opaque) or 32-bit V5 with alpha.

use alloc::vec::Vec;

use super::{Image, ImageError};

const MAX_DIM: u32 = 16384;
const MAX_PIXELS: u64 = 64 << 20;

#[inline]
fn u16le(b: &[u8], o: usize) -> Option<u16> {
    Some(u16::from_le_bytes([*b.get(o)?, *b.get(o + 1)?]))
}
#[inline]
fn u32le(b: &[u8], o: usize) -> Option<u32> {
    Some(u32::from_le_bytes([*b.get(o)?, *b.get(o + 1)?, *b.get(o + 2)?, *b.get(o + 3)?]))
}

/// One channel described by a bit mask: position + width, scaled to 8 bits.
#[derive(Clone, Copy)]
struct Mask {
    mask: u32,
    shift: u32,
    max: u32,
}

impl Mask {
    fn new(mask: u32) -> Mask {
        if mask == 0 {
            return Mask { mask: 0, shift: 0, max: 0 };
        }
        let shift = mask.trailing_zeros();
        Mask { mask, shift, max: mask >> shift }
    }
    #[inline]
    fn get(&self, v: u32) -> u32 {
        if self.max == 0 {
            return 0;
        }
        let x = (v & self.mask) >> self.shift;
        if self.max == 255 {
            x
        } else {
            (x as u64 * 255 / self.max as u64) as u32
        }
    }
}

pub fn decode(b: &[u8]) -> Result<Image, ImageError> {
    if b.len() < 26 || &b[..2] != b"BM" {
        return Err(ImageError::BadSignature);
    }
    let t = ImageError::Truncated;
    let data_off = u32le(b, 10).ok_or(t)? as usize;
    let dib = u32le(b, 14).ok_or(t)? as usize;
    let (width, height_raw, bpp, compression) = if dib == 12 {
        // OS/2 BITMAPCOREHEADER: 16-bit dimensions, no compression.
        (u16le(b, 18).ok_or(t)? as i32, u16le(b, 20).ok_or(t)? as i16 as i32, u16le(b, 24).ok_or(t)?, 0)
    } else if dib >= 40 {
        (u32le(b, 18).ok_or(t)? as i32, u32le(b, 22).ok_or(t)? as i32, u16le(b, 28).ok_or(t)?, u32le(b, 30).ok_or(t)?)
    } else {
        return Err(ImageError::Unsupported);
    };
    if width <= 0 || height_raw == 0 || height_raw == i32::MIN {
        return Err(ImageError::Corrupt);
    }
    let w = width as u32;
    let top_down = height_raw < 0;
    let h = height_raw.unsigned_abs();
    if w > MAX_DIM || h > MAX_DIM || w as u64 * h as u64 > MAX_PIXELS {
        return Err(ImageError::Corrupt);
    }
    match (bpp, compression) {
        (1 | 4 | 8 | 24, 0) | (16 | 32, 0 | 3 | 6) | (8, 1) | (4, 2) => {}
        _ => return Err(ImageError::Unsupported),
    }

    // Palette (follows the header; BITFIELDS masks sit between the two for V3).
    let mut palette: Vec<u32> = Vec::new();
    if bpp <= 8 {
        let entry = if dib == 12 { 3 } else { 4 };
        let declared = if dib >= 40 { u32le(b, 46).ok_or(t)? as usize } else { 0 };
        let n = if declared == 0 || declared > 256 { 1usize << bpp } else { declared };
        let start = 14 + dib;
        for i in 0..n {
            let o = start + i * entry;
            if o + 3 > b.len() {
                break;
            }
            palette.push(0xff00_0000 | (b[o + 2] as u32) << 16 | (b[o + 1] as u32) << 8 | b[o] as u32);
        }
        if palette.is_empty() {
            return Err(ImageError::Truncated);
        }
    }

    // Channel masks.
    let (mut mr, mut mg, mut mb, mut ma) = match bpp {
        16 => (0x7c00, 0x03e0, 0x001f, 0),
        _ => (0x00ff_0000, 0x0000_ff00, 0x0000_00ff, 0),
    };
    if compression == 3 || compression == 6 {
        let mo = 14 + 40; // V3: masks after the header; V4/V5: same offset, inside it
        mr = u32le(b, mo).ok_or(t)?;
        mg = u32le(b, mo + 4).ok_or(t)?;
        mb = u32le(b, mo + 8).ok_or(t)?;
        if compression == 6 || dib >= 56 {
            ma = u32le(b, mo + 12).ok_or(t)?;
        }
    }
    let (cr, cg, cb, ca) = (Mask::new(mr), Mask::new(mg), Mask::new(mb), Mask::new(ma));

    let mut img = Image::new(w, h);
    let pal = |i: usize| palette.get(i).copied().unwrap_or(0xff00_0000);
    let row_of = |file_row: u32| if top_down { file_row } else { h - 1 - file_row };

    if compression == 1 || compression == 2 {
        if top_down {
            return Err(ImageError::Corrupt);
        }
        decode_rle(b.get(data_off..).ok_or(t)?, &mut img, compression == 2, &pal);
        return Ok(img);
    }

    let row_stride = ((w as usize * bpp as usize + 31) / 32) * 4;
    let need = data_off.checked_add(row_stride * h as usize).ok_or(ImageError::Corrupt)?;
    if need > b.len() {
        return Err(t);
    }
    let mut any_alpha = false;
    for fr in 0..h {
        let src = &b[data_off + fr as usize * row_stride..][..row_stride];
        let out = &mut img.px[row_of(fr) as usize * w as usize..][..w as usize];
        for x in 0..w as usize {
            out[x] = match bpp {
                1 | 4 | 8 => {
                    let bit = x * bpp as usize;
                    let byte = src[bit / 8];
                    let shift = 8 - bpp as usize - bit % 8;
                    pal(((byte >> shift) as usize) & ((1 << bpp) - 1))
                }
                24 => {
                    let p = x * 3;
                    0xff00_0000 | (src[p + 2] as u32) << 16 | (src[p + 1] as u32) << 8 | src[p] as u32
                }
                _ => {
                    let v = if bpp == 16 {
                        u16::from_le_bytes([src[x * 2], src[x * 2 + 1]]) as u32
                    } else {
                        u32::from_le_bytes([src[x * 4], src[x * 4 + 1], src[x * 4 + 2], src[x * 4 + 3]])
                    };
                    let a = if ca.max != 0 {
                        ca.get(v)
                    } else if bpp == 32 && compression == 0 {
                        v >> 24
                    } else {
                        0xff
                    };
                    if a != 0 {
                        any_alpha = true;
                    }
                    a << 24 | cr.get(v) << 16 | cg.get(v) << 8 | cb.get(v)
                }
            };
        }
    }
    // 32-bit BMPs frequently store 0 in the alpha byte to mean "opaque". If no
    // pixel had a non-zero alpha, treat the whole image as opaque.
    if bpp >= 16 && !any_alpha {
        for p in img.px.iter_mut() {
            *p |= 0xff00_0000;
        }
    }
    Ok(img)
}

/// RLE8 / RLE4 (always bottom-up). Unwritten pixels stay transparent.
fn decode_rle(d: &[u8], img: &mut Image, four: bool, pal: &dyn Fn(usize) -> u32) {
    let (w, h) = (img.w, img.h);
    let (mut x, mut y) = (0u32, 0u32); // y counts file rows from the bottom
    let mut i = 0usize;
    let put = |x: u32, y: u32, idx: usize, img: &mut Image| {
        if x < w && y < h {
            img.px[((h - 1 - y) * w + x) as usize] = pal(idx);
        }
    };
    while i + 1 < d.len() && y < h {
        let (n, v) = (d[i] as u32, d[i + 1]);
        i += 2;
        if n > 0 {
            for k in 0..n {
                let idx = if four { if k % 2 == 0 { v >> 4 } else { v & 15 } } else { v };
                put(x, y, idx as usize, img);
                x += 1;
            }
            continue;
        }
        match v {
            0 => {
                x = 0;
                y += 1;
            }
            1 => break,
            2 => {
                if i + 1 >= d.len() {
                    break;
                }
                x += d[i] as u32;
                y += d[i + 1] as u32;
                i += 2;
            }
            n => {
                let n = n as usize;
                let bytes = if four { (n + 1) / 2 } else { n };
                if i + bytes > d.len() {
                    break;
                }
                for k in 0..n {
                    let idx = if four {
                        let byte = d[i + k / 2];
                        if k % 2 == 0 { byte >> 4 } else { byte & 15 }
                    } else {
                        d[i + k]
                    };
                    put(x, y, idx as usize, img);
                    x += 1;
                }
                i += (bytes + 1) & !1; // absolute runs are word-aligned
            }
        }
    }
}

/// Encode as BMP: 24-bit BI_RGB when every pixel is opaque (the most widely
/// readable form), else 32-bit BGRA with a BITMAPV5HEADER alpha mask.
pub fn encode(img: &Image) -> Vec<u8> {
    let (w, h) = (img.w as usize, img.h as usize);
    let n = (w * h).min(img.px.len());
    let opaque = img.px[..n].iter().all(|&p| p >> 24 == 0xff);
    // V5 header for alpha: macOS ImageIO rejects 32-bit BITFIELDS with V4.
    let (bpp, dib) = if opaque { (24usize, 40usize) } else { (32, 124) };
    let stride = ((w * bpp / 8) + 3) & !3;
    let data_off = 14 + dib;
    let size = data_off + stride * h;

    let mut f: Vec<u8> = Vec::with_capacity(size);
    f.extend_from_slice(b"BM");
    f.extend_from_slice(&(size as u32).to_le_bytes());
    f.extend_from_slice(&[0; 4]);
    f.extend_from_slice(&(data_off as u32).to_le_bytes());
    f.extend_from_slice(&(dib as u32).to_le_bytes());
    f.extend_from_slice(&(w as i32).to_le_bytes());
    f.extend_from_slice(&(h as i32).to_le_bytes()); // positive: bottom-up
    f.extend_from_slice(&1u16.to_le_bytes());
    f.extend_from_slice(&(bpp as u16).to_le_bytes());
    f.extend_from_slice(&(if opaque { 0u32 } else { 3 }).to_le_bytes());
    f.extend_from_slice(&((stride * h) as u32).to_le_bytes());
    f.extend_from_slice(&2835u32.to_le_bytes()); // 72 DPI
    f.extend_from_slice(&2835u32.to_le_bytes());
    f.extend_from_slice(&[0; 8]); // palette counts
    if !opaque {
        for m in [0x00ff_0000u32, 0x0000_ff00, 0x0000_00ff, 0xff00_0000] {
            f.extend_from_slice(&m.to_le_bytes());
        }
        f.extend_from_slice(b"BGRs"); // LCS_sRGB, little-endian 'sRGB'
        f.extend_from_slice(&[0; 36 + 12]); // endpoints + gamma
        f.extend_from_slice(&4u32.to_le_bytes()); // LCS_GM_IMAGES
        f.extend_from_slice(&[0; 12]); // no ICC profile, reserved
    }
    for y in (0..h).rev() {
        let row_start = f.len();
        for x in 0..w {
            let p = img.px.get(y * w + x).copied().unwrap_or(0);
            f.extend_from_slice(&[p as u8, (p >> 8) as u8, (p >> 16) as u8]);
            if !opaque {
                f.push((p >> 24) as u8);
            }
        }
        while f.len() - row_start < stride {
            f.push(0);
        }
    }
    f
}
