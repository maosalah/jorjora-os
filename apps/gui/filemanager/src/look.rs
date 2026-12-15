//! Previews: what Quick Look (Space) and the preview pane show for a file —
//! the decoded image, the first lines of a text file, a folder's item count,
//! or just the kind for anything else. Loading is bounded (file size, line
//! count) so previewing a huge or binary file can't stall or exhaust the app.

use alloc::string::String;
use alloc::vec::Vec;
use mikro_gui::image::{self, Image};
use mikro_gui::sys;

use crate::fsops::{self, cpath, ext_of};

/// Largest image file decoded for a preview.
const MAX_IMAGE_BYTES: u64 = 6 * 1024 * 1024;
/// Text read for a preview.
const MAX_TEXT_BYTES: usize = 24 * 1024;

pub enum Body {
    Image(Image),
    /// Lines (tabs expanded) and whether the file continues past them.
    Text(Vec<String>, bool),
    Folder(usize),
    /// No preview for this kind (the card shows its icon + facts).
    None,
    /// Couldn't read / decode: the reason (a catalog key, translated when drawn).
    Error(&'static str),
}

pub struct Look {
    pub path: String,
    pub body: Body,
}

pub fn is_image(name: &str) -> bool {
    matches!(ext_of(name).to_ascii_lowercase().as_str(), "png" | "jpg" | "jpeg" | "bmp" | "svg" | "ico" | "gif")
}

pub fn is_text(name: &str) -> bool {
    matches!(
        ext_of(name).to_ascii_lowercase().as_str(),
        "txt" | "md" | "conf" | "log" | "sh" | "json" | "toml" | "rs" | "html" | "htm" | "css" | "js" | "cfg" | "ini"
            | "csv" | "xml" | "c" | "h" | "py" | "layout"
    )
}

/// Whether `name` gets a real preview (so the pane reserves room for it).
pub fn previewable(name: &str, is_dir: bool) -> bool {
    !is_dir && (is_image(name) || is_text(name) || ext_of(name).is_empty())
}

fn read_head(path: &str, max: usize) -> Result<Vec<u8>, i64> {
    let fd = sys::open(&cpath(path), sys::O_RDONLY, 0);
    if fd < 0 {
        return Err(fd);
    }
    let mut out = alloc::vec![0u8; max];
    let mut got = 0;
    while got < max {
        let n = sys::read(fd, &mut out[got..]);
        if n <= 0 {
            break;
        }
        got += n as usize;
    }
    sys::close(fd);
    out.truncate(got);
    Ok(out)
}

/// Load the preview of `path` (`size` from its listing). `max_lines` bounds
/// a text preview.
pub fn load(path: &str, is_dir: bool, size: u64, max_lines: usize) -> Look {
    let name = fsops::base_name(path);
    let body = if is_dir {
        Body::Folder(fsops::list_names(path).map(|v| v.len()).unwrap_or(0))
    } else if is_image(name) {
        if size > MAX_IMAGE_BYTES {
            Body::Error("files.look.too_large")
        } else {
            match sys::read_file_all(&cpath(path)) {
                Some(bytes) => match image::decode(&bytes) {
                    Ok(img) => Body::Image(img),
                    Err(_) => Body::Error("files.look.bad_image"),
                },
                None => Body::Error("files.look.cant_read"),
            }
        }
    } else if is_text(name) || ext_of(name).is_empty() {
        match read_head(path, MAX_TEXT_BYTES) {
            Ok(bytes) => {
                if bytes.iter().any(|&b| b == 0) || (ext_of(name).is_empty() && bytes.starts_with(b"\x7fELF")) {
                    Body::None
                } else {
                    let text = String::from_utf8_lossy(&bytes);
                    let mut lines = Vec::new();
                    for l in text.lines().take(max_lines) {
                        lines.push(l.replace('\t', "    ").replace('\r', ""));
                    }
                    let more = text.lines().count() > max_lines || bytes.len() >= MAX_TEXT_BYTES;
                    Body::Text(lines, more)
                }
            }
            Err(_) => Body::Error("files.look.cant_read"),
        }
    } else {
        Body::None
    };
    Look { path: String::from(path), body }
}

/// Largest image decoded for an icon-view thumbnail.
pub const MAX_THUMB_BYTES: u64 = 2 * 1024 * 1024;
/// Thumbnail edge (logical px × 2 for the supersampled canvas).
pub const THUMB_PX: u32 = 192;

/// Decode `path` and shrink it to a thumbnail.
pub fn thumbnail(path: &str, size: u64) -> Option<Image> {
    if size > MAX_THUMB_BYTES {
        return None;
    }
    let bytes = sys::read_file_all(&cpath(path))?;
    let img = image::decode(&bytes).ok()?;
    Some(shrink(&img, THUMB_PX))
}

/// Box-filtered copy of `img` no larger than `max`×`max` (aspect kept).
pub fn shrink(img: &Image, max: u32) -> Image {
    let (w, h) = (img.w.max(1), img.h.max(1));
    if img.px.len() < (w as usize) * (h as usize) {
        return Image::new(1, 1);
    }
    if w <= max && h <= max {
        return Image { w, h, px: img.px.clone() };
    }
    let (tw, th) = if w >= h { (max, (h * max / w).max(1)) } else { ((w * max / h).max(1), max) };
    let mut out = Image::new(tw, th);
    for ty in 0..th {
        let (y0, y1) = (ty * h / th, ((ty + 1) * h / th).max(ty * h / th + 1));
        for tx in 0..tw {
            let (x0, x1) = (tx * w / tw, ((tx + 1) * w / tw).max(tx * w / tw + 1));
            let (mut a, mut r, mut g, mut b, mut n) = (0u32, 0u32, 0u32, 0u32, 0u32);
            for y in y0..y1.min(h) {
                let row = (y * w) as usize;
                for x in x0..x1.min(w) {
                    let p = img.px[row + x as usize];
                    a += p >> 24;
                    r += (p >> 16) & 0xFF;
                    g += (p >> 8) & 0xFF;
                    b += p & 0xFF;
                    n += 1;
                }
            }
            let n = n.max(1);
            out.px[(ty * tw + tx) as usize] = ((a / n) << 24) | ((r / n) << 16) | ((g / n) << 8) | (b / n);
        }
    }
    out
}
