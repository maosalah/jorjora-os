//! Image file input / output: decode any supported format into the editor's
//! ARGB buffer (shrinking oversized images to the editor's limits) and encode
//! PNG / JPEG / BMP chosen by the file extension.

use alloc::string::String;
use alloc::vec::Vec;
use mikro_gui::image;
use mikro_gui::sys;

use crate::filters;

/// Largest image side and pixel count the editor works with (two full
/// buffers — image + gesture snapshot — must fit the heap with the window).
pub const MAX_SIDE: i32 = 4096;
pub const MAX_PX: i64 = 3_145_728;

/// Formats Open accepts (decoded by `mikro_image`).
pub const OPEN_EXTS: &[&str] = &["png", "jpg", "jpeg", "gif", "bmp", "ico"];
/// Formats Save writes (chosen by extension; PNG is the default).
pub const SAVE_EXTS: &[&str] = &["png", "jpg", "jpeg", "bmp"];

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Fmt {
    Png,
    Jpeg,
    Bmp,
}

pub fn ext_of(name: &str) -> Option<&str> {
    let b = base(name);
    match b.rfind('.') {
        Some(i) if i > 0 => Some(&b[i + 1..]),
        _ => None,
    }
}

pub fn has_ext(name: &str, ext: &str) -> bool {
    ext_of(name).map_or(false, |e| e.eq_ignore_ascii_case(ext))
}

/// The save format for a file name (None = not writable).
pub fn fmt_of(name: &str) -> Option<Fmt> {
    let e = ext_of(name)?;
    if e.eq_ignore_ascii_case("png") {
        Some(Fmt::Png)
    } else if e.eq_ignore_ascii_case("jpg") || e.eq_ignore_ascii_case("jpeg") {
        Some(Fmt::Jpeg)
    } else if e.eq_ignore_ascii_case("bmp") {
        Some(Fmt::Bmp)
    } else {
        None
    }
}

pub fn is_image_name(name: &str) -> bool {
    OPEN_EXTS.iter().any(|e| has_ext(name, e))
}

pub fn base(p: &str) -> &str {
    match p.rfind('/') {
        Some(i) => &p[i + 1..],
        None => p,
    }
}

pub fn stem(name: &str) -> &str {
    match name.rfind('.') {
        Some(i) if i > 0 => &name[..i],
        _ => name,
    }
}

pub fn cstr(p: &str) -> Vec<u8> {
    let mut v = Vec::with_capacity(p.len() + 1);
    v.extend_from_slice(p.as_bytes());
    v.push(0);
    v
}

/// The directory to open a dialog in: the document's folder, else home.
pub fn dir_of(path: Option<&str>) -> String {
    match path {
        Some(p) => match p.trim_end_matches('/').rfind('/') {
            Some(0) | None => String::from("/"),
            Some(i) => String::from(&p[..i]),
        },
        None => String::from("/Users/user"),
    }
}

pub struct Loaded {
    pub w: i32,
    pub h: i32,
    pub px: Vec<u32>,
    /// The image was shrunk to fit the editor's limits.
    pub scaled: bool,
}

/// Read + decode `path`.
pub fn load(path: &str) -> Option<Loaded> {
    let bytes = sys::read_file_all(&cstr(path))?;
    let img = image::decode(&bytes).ok()?;
    drop(bytes);
    let (w, h) = (img.w as i32, img.h as i32);
    if w <= 0 || h <= 0 || img.px.len() < (w as usize) * (h as usize) {
        return None;
    }
    let (nw, nh) = fit_limits(w, h);
    if (nw, nh) == (w, h) {
        return Some(Loaded { w, h, px: img.px, scaled: false });
    }
    let px = filters::resize(&img.px, w, h, nw, nh);
    Some(Loaded { w: nw, h: nh, px, scaled: true })
}

/// Shrink (w, h) proportionally to the editor's limits.
pub fn fit_limits(w: i32, h: i32) -> (i32, i32) {
    let (mut nw, mut nh) = (w as i64, h as i64);
    let side = nw.max(nh);
    if side > MAX_SIDE as i64 {
        nw = nw * MAX_SIDE as i64 / side;
        nh = nh * MAX_SIDE as i64 / side;
    }
    if nw * nh > MAX_PX {
        // Scale both by sqrt(MAX_PX / area) (both roots in Q16).
        let k = crate::raster::isqrt((MAX_PX as u64) << 32) as i64;
        let a = crate::raster::isqrt(((nw * nh) as u64) << 32) as i64;
        nw = nw * k / a;
        nh = nh * k / a;
    }
    (nw.max(1) as i32, nh.max(1) as i32)
}

/// Encode the image for `fmt`. Formats without alpha are flattened on white.
/// None if the encoder produced nothing.
pub fn encode(px: &[u32], w: i32, h: i32, fmt: Fmt, quality: u8) -> Option<Vec<u8>> {
    let opaque = |px: &[u32]| -> Vec<u32> { filters::flatten(px, 0xFFFFFF) };
    let out = match fmt {
        Fmt::Png => image::png::encode(&image::Image { w: w as u32, h: h as u32, px: px.to_vec() }),
        Fmt::Jpeg => image::jpeg::encode(&image::Image { w: w as u32, h: h as u32, px: opaque(px) }, quality.clamp(1, 100)),
        Fmt::Bmp => {
            let flat = opaque(px);
            let v = image::bmp::encode(&image::Image { w: w as u32, h: h as u32, px: flat.clone() });
            if v.is_empty() { encode_bmp24(&flat, w as u32, h as u32) } else { v }
        }
    };
    if out.is_empty() { None } else { Some(out) }
}

/// 24-bit BMP, bottom-up, BGR, rows padded to 4 bytes (fallback encoder).
pub fn encode_bmp24(buf: &[u32], w: u32, h: u32) -> Vec<u8> {
    let row_bytes = ((w * 3 + 3) / 4) * 4;
    let pix_size = row_bytes * h;
    let file_size = 54 + pix_size;
    let mut out: Vec<u8> = Vec::with_capacity(file_size as usize);
    out.extend_from_slice(b"BM");
    out.extend_from_slice(&file_size.to_le_bytes());
    out.extend_from_slice(&0u32.to_le_bytes());
    out.extend_from_slice(&54u32.to_le_bytes());
    out.extend_from_slice(&40u32.to_le_bytes());
    out.extend_from_slice(&(w as i32).to_le_bytes());
    out.extend_from_slice(&(h as i32).to_le_bytes());
    out.extend_from_slice(&1u16.to_le_bytes());
    out.extend_from_slice(&24u16.to_le_bytes());
    out.extend_from_slice(&0u32.to_le_bytes());
    out.extend_from_slice(&pix_size.to_le_bytes());
    out.extend_from_slice(&2835u32.to_le_bytes());
    out.extend_from_slice(&2835u32.to_le_bytes());
    out.extend_from_slice(&0u32.to_le_bytes());
    out.extend_from_slice(&0u32.to_le_bytes());
    for y in (0..h).rev() {
        let mut written = 0u32;
        for x in 0..w {
            let px = buf[(y * w + x) as usize];
            out.push((px & 0xFF) as u8);
            out.push(((px >> 8) & 0xFF) as u8);
            out.push(((px >> 16) & 0xFF) as u8);
            written += 3;
        }
        while written < row_bytes {
            out.push(0);
            written += 1;
        }
    }
    out
}
