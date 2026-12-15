//! Pure helpers for Photos: file-type checks, image-header sniffing, the
//! thumbnail-cache key, favorites parsing, grouping by date, the thumbnail
//! grid geometry (shared by the painter and hit-testing), and the square
//! thumbnail resampler.
//!
//! Nothing here touches syscalls or the GUI — it only needs `alloc`, so the
//! host test harness (`tests/gui-host/tests/photos_model.rs`) compiles this
//! file verbatim.

use alloc::format;
use alloc::string::String;
use alloc::vec::Vec;

/// Extensions the library lists (lower case).
pub const PHOTO_EXTS: &[&str] = &["png", "jpg", "jpeg", "gif", "bmp"];

/// Side of the square base thumbnail kept in the on-disk cache.
pub const THUMB_BASE: u32 = 256;
/// Bumped whenever the cached thumbnail format changes (part of the key).
pub const THUMB_VERSION: u8 = 1;

// ── Paths ────────────────────────────────────────────────────────────────────

/// Lower-case extension of `name` ("" for none or a dot-file).
pub fn ext_of(name: &str) -> String {
    let base = base_name(name);
    match base.rfind('.') {
        Some(i) if i > 0 => base[i + 1..].to_ascii_lowercase(),
        _ => String::new(),
    }
}

/// A visible file with an image extension the library shows.
pub fn is_photo_name(name: &str) -> bool {
    let base = base_name(name);
    !base.starts_with('.') && PHOTO_EXTS.contains(&ext_of(base).as_str())
}

pub fn base_name(p: &str) -> &str {
    match p.rfind('/') {
        Some(i) => &p[i + 1..],
        None => p,
    }
}

pub fn parent_dir(p: &str) -> &str {
    match p.rfind('/') {
        Some(0) => "/",
        Some(i) => &p[..i],
        None => ".",
    }
}

pub fn join(dir: &str, name: &str) -> String {
    let mut s = String::from(dir);
    if !s.ends_with('/') {
        s.push('/');
    }
    s.push_str(name);
    s
}

/// `p` lies strictly inside the folder `root`.
pub fn is_within(p: &str, root: &str) -> bool {
    let root = root.trim_end_matches('/');
    p.len() > root.len() + 1 && p.starts_with(root) && p.as_bytes()[root.len()] == b'/'
}

/// `name` with " 2", " 3", … inserted before the extension (`n` ≥ 2).
pub fn numbered_name(name: &str, n: u32) -> String {
    match name.rfind('.') {
        Some(i) if i > 0 => format!("{} {}{}", &name[..i], n, &name[i..]),
        _ => format!("{} {}", name, n),
    }
}

/// A folder name typed by the user, cleaned: trimmed, no path separators or
/// control characters, not "." / "..", at most 64 bytes. `None` if empty.
pub fn clean_album_name(s: &str) -> Option<String> {
    let mut out = String::new();
    for c in s.trim().chars() {
        if c == '/' || c == '\\' || (c as u32) < 0x20 {
            continue;
        }
        if out.len() + c.len_utf8() > 64 {
            break;
        }
        out.push(c);
    }
    let out = String::from(out.trim());
    if out.is_empty() || out == "." || out == ".." || out.starts_with('.') {
        None
    } else {
        Some(out)
    }
}

// ── Formats ──────────────────────────────────────────────────────────────────

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Format {
    Png,
    Jpeg,
    Gif,
    Bmp,
    Unknown,
}

impl Format {
    pub fn label(self) -> &'static str {
        match self {
            Format::Png => "PNG",
            Format::Jpeg => "JPEG",
            Format::Gif => "GIF",
            Format::Bmp => "BMP",
            Format::Unknown => "—",
        }
    }
    pub fn from_name(name: &str) -> Format {
        match ext_of(name).as_str() {
            "png" => Format::Png,
            "jpg" | "jpeg" => Format::Jpeg,
            "gif" => Format::Gif,
            "bmp" => Format::Bmp,
            _ => Format::Unknown,
        }
    }
}

fn be16(b: &[u8], o: usize) -> Option<u32> {
    Some(((*b.get(o)? as u32) << 8) | *b.get(o + 1)? as u32)
}
fn le16(b: &[u8], o: usize) -> Option<u32> {
    Some((*b.get(o)? as u32) | ((*b.get(o + 1)? as u32) << 8))
}
fn be32(b: &[u8], o: usize) -> Option<u32> {
    Some((be16(b, o)? << 16) | be16(b, o + 2)?)
}
fn le32(b: &[u8], o: usize) -> Option<u32> {
    Some(le16(b, o)? | (le16(b, o + 2)? << 16))
}

/// Format and pixel dimensions from an image file's first bytes, without
/// decoding it (PNG IHDR, GIF screen descriptor, BMP header, JPEG SOFn).
/// JPEG sizes are as stored (before any EXIF rotation).
pub fn sniff(b: &[u8]) -> Option<(Format, u32, u32)> {
    if b.len() >= 24 && &b[..8] == b"\x89PNG\r\n\x1a\n" {
        return Some((Format::Png, be32(b, 16)?, be32(b, 20)?));
    }
    if b.len() >= 10 && (&b[..6] == b"GIF87a" || &b[..6] == b"GIF89a") {
        return Some((Format::Gif, le16(b, 6)?, le16(b, 8)?));
    }
    if b.len() >= 26 && &b[..2] == b"BM" {
        let w = le32(b, 18)? as i32;
        let h = le32(b, 22)? as i32;
        return Some((Format::Bmp, w.unsigned_abs(), h.unsigned_abs()));
    }
    if b.len() >= 4 && b[0] == 0xFF && b[1] == 0xD8 {
        let mut i = 2;
        while i + 1 < b.len() {
            if b[i] != 0xFF {
                i += 1;
                continue;
            }
            let m = b[i + 1];
            if m == 0xFF {
                i += 1; // fill byte
                continue;
            }
            i += 2;
            // Stand-alone markers carry no length.
            if m == 0x01 || m == 0xD8 || (0xD0..=0xD7).contains(&m) {
                continue;
            }
            if m == 0xD9 || m == 0xDA {
                return None; // end of image / start of scan before any SOF
            }
            let len = be16(b, i)? as usize;
            if (0xC0..=0xCF).contains(&m) && m != 0xC4 && m != 0xC8 && m != 0xCC {
                let h = be16(b, i + 3)?;
                let w = be16(b, i + 5)?;
                return Some((Format::Jpeg, w, h));
            }
            if len < 2 {
                return None;
            }
            i += len;
        }
        return None;
    }
    None
}

// ── Thumbnail cache key ──────────────────────────────────────────────────────

pub const FNV_OFFSET: u64 = 0xcbf2_9ce4_8422_2325;

pub fn fnv1a(bytes: &[u8], mut h: u64) -> u64 {
    for &b in bytes {
        h ^= b as u64;
        h = h.wrapping_mul(0x0100_0000_01b3);
    }
    h
}

/// Cache key of a photo's thumbnail: the path, file size and modification
/// time (any edit gives a new key, so stale thumbnails are never shown).
pub fn thumb_key(path: &str, size: u64, mtime: i64) -> u64 {
    let mut h = fnv1a(path.as_bytes(), FNV_OFFSET);
    h = fnv1a(&[0, THUMB_VERSION], h);
    h = fnv1a(&size.to_le_bytes(), h);
    h = fnv1a(&mtime.to_le_bytes(), h);
    h = fnv1a(&THUMB_BASE.to_le_bytes(), h);
    h
}

/// File name of a cached thumbnail inside the cache folder.
pub fn thumb_file_name(key: u64) -> String {
    format!("{:016x}.png", key)
}

// ── Favorites ────────────────────────────────────────────────────────────────

/// Parse the favorites file: one absolute path per line; blank lines and
/// `#` comments are ignored, duplicates dropped (first wins).
pub fn parse_favorites(text: &str) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for line in text.lines() {
        let l = line.trim_end_matches('\r');
        let t = l.trim();
        if t.is_empty() || t.starts_with('#') || !t.starts_with('/') {
            continue;
        }
        if !out.iter().any(|p| p == t) {
            out.push(String::from(t));
        }
    }
    out
}

pub fn serialize_favorites(list: &[String]) -> String {
    let mut s = String::from("# Photos favorites (one path per line)\n");
    for p in list {
        if p.contains('\n') {
            continue;
        }
        s.push_str(p);
        s.push('\n');
    }
    s
}

// ── Dates ────────────────────────────────────────────────────────────────────

pub const DAY: i64 = 86_400;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum GroupBy {
    Day,
    Month,
}

/// (year, month 1..=12, day 1..=31) of a day number since 1970-01-01.
pub fn civil(days: i64) -> (i64, u8, u8) {
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = yoe + era * 400 + if m <= 2 { 1 } else { 0 };
    (y, m as u8, d as u8)
}

/// Group key of a local timestamp: its day number, or year×12 + month−1.
pub fn group_key(local_secs: i64, by: GroupBy) -> i64 {
    let d = local_secs.div_euclid(DAY);
    match by {
        GroupBy::Day => d,
        GroupBy::Month => {
            let (y, m, _) = civil(d);
            y * 12 + (m as i64 - 1)
        }
    }
}

/// Inverse of a month key: (year, month).
pub fn month_of_key(key: i64) -> (i64, u8) {
    (key.div_euclid(12), (key.rem_euclid(12) + 1) as u8)
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Section {
    pub key: i64,
    pub start: usize,
    pub len: usize,
}

/// Runs of equal group keys over `local_times` (already sorted newest
/// first), in order.
pub fn sections(local_times: &[i64], by: GroupBy) -> Vec<Section> {
    let mut out: Vec<Section> = Vec::new();
    for (i, &t) in local_times.iter().enumerate() {
        let k = group_key(t, by);
        match out.last_mut() {
            Some(s) if s.key == k => s.len += 1,
            _ => out.push(Section { key: k, start: i, len: 1 }),
        }
    }
    out
}

// ── Grid geometry ────────────────────────────────────────────────────────────

/// The thumbnail grid in content coordinates (left-to-right; the caller
/// mirrors x for right-to-left locales). Sections stack vertically: a
/// header, then rows of square tiles. Tiles keep the requested size (so a
/// window resize never invalidates the cached thumbnails); the columns are
/// centred in the width.
#[derive(Clone, Debug, Default)]
pub struct Grid {
    /// x of the first column.
    pub x0: i32,
    pub gap: i32,
    pub cols: i32,
    pub tile: i32,
    pub header_h: i32,
    /// Per section: (top y, first flat index, item count).
    pub secs: Vec<(i32, usize, usize)>,
    pub total_h: i32,
}

impl Grid {
    /// Lay out sections of `sec_lens` items in a column `width` wide with
    /// `tile`-sized squares (shrunk only when not even one column fits).
    pub fn new(sec_lens: &[usize], width: i32, tile: i32, gap: i32, pad: i32, header_h: i32) -> Grid {
        let avail = (width - 2 * pad).max(1);
        let tile = tile.max(8).min(avail);
        let cols = ((avail + gap) / (tile + gap)).max(1);
        let used = cols * tile + (cols - 1) * gap;
        let x0 = pad + (avail - used).max(0) / 2;
        let mut secs = Vec::with_capacity(sec_lens.len());
        let mut y = pad / 2;
        let mut start = 0usize;
        for &n in sec_lens {
            secs.push((y, start, n));
            let rows = (n as i32 + cols - 1) / cols;
            y += header_h + rows * (tile + gap);
            start += n;
        }
        Grid { x0, gap, cols, tile, header_h, secs, total_h: y + pad }
    }

    pub fn count(&self) -> usize {
        self.secs.last().map_or(0, |&(_, s, n)| s + n)
    }

    /// Section and index-in-section of flat item `i`.
    pub fn locate(&self, i: usize) -> Option<(usize, usize)> {
        // Sections are in flat order: binary search the last start ≤ i.
        let k = self.secs.partition_point(|&(_, s, _)| s <= i);
        if k == 0 {
            return None;
        }
        let (_, s, n) = self.secs[k - 1];
        if i < s + n { Some((k - 1, i - s)) } else { None }
    }

    /// Rect (x, y, w, h) of flat item `i`.
    pub fn item_rect(&self, i: usize) -> Option<(i32, i32, i32, i32)> {
        let (sec, j) = self.locate(i)?;
        let (y0, _, _) = self.secs[sec];
        let (c, r) = (j as i32 % self.cols, j as i32 / self.cols);
        let x = self.x0 + c * (self.tile + self.gap);
        let y = y0 + self.header_h + r * (self.tile + self.gap);
        Some((x, y, self.tile, self.tile))
    }

    /// The flat item under (x, y), if any.
    pub fn hit(&self, x: i32, y: i32) -> Option<usize> {
        let k = self.secs.partition_point(|&(y0, _, _)| y0 <= y);
        if k == 0 {
            return None;
        }
        let (y0, s, n) = self.secs[k - 1];
        let ry = y - y0 - self.header_h;
        let rx = x - self.x0;
        if ry < 0 || rx < 0 {
            return None;
        }
        let pitch = self.tile + self.gap;
        let (c, r) = (rx / pitch, ry / pitch);
        if c >= self.cols || rx % pitch >= self.tile || ry % pitch >= self.tile {
            return None;
        }
        let j = (r * self.cols + c) as usize;
        if j < n { Some(s + j) } else { None }
    }

    /// Flat items whose tiles intersect the rectangle spanned by two points
    /// (a rubber-band selection).
    pub fn items_in(&self, ax: i32, ay: i32, bx: i32, by: i32) -> Vec<usize> {
        let (x0, x1) = (ax.min(bx), ax.max(bx));
        let (y0, y1) = (ay.min(by), ay.max(by));
        let mut out = Vec::new();
        for &(sy, s, n) in &self.secs {
            let rows = (n as i32 + self.cols - 1) / self.cols;
            let bottom = sy + self.header_h + rows * (self.tile + self.gap);
            if bottom < y0 || sy > y1 {
                continue;
            }
            for j in 0..n {
                let (c, r) = (j as i32 % self.cols, j as i32 / self.cols);
                let tx = self.x0 + c * (self.tile + self.gap);
                let ty = sy + self.header_h + r * (self.tile + self.gap);
                if tx < x1 && tx + self.tile > x0 && ty < y1 && ty + self.tile > y0 {
                    out.push(s + j);
                }
            }
        }
        out
    }

    /// Keyboard navigation from flat item `i`: `dx` moves along a row (±1),
    /// `dy` moves a row up/down, crossing section boundaries and keeping
    /// the column where the target row is long enough.
    pub fn nav(&self, i: usize, dx: i32, dy: i32) -> usize {
        let n = self.count();
        if n == 0 {
            return 0;
        }
        if dx != 0 {
            return (i as i64 + dx as i64).clamp(0, n as i64 - 1) as usize;
        }
        let Some((sec, j)) = self.locate(i) else { return i.min(n - 1) };
        let (_, s, len) = self.secs[sec];
        let cols = self.cols as usize;
        let (col, row) = (j % cols, j / cols);
        let rows = (len + cols - 1) / cols;
        if dy > 0 {
            if row + 1 < rows {
                return s + (j + cols).min(len - 1);
            }
            if sec + 1 < self.secs.len() {
                let (_, s2, len2) = self.secs[sec + 1];
                return s2 + col.min(len2 - 1);
            }
            i
        } else if dy < 0 {
            if row > 0 {
                return s + j - cols;
            }
            if sec > 0 {
                let (_, s2, len2) = self.secs[sec - 1];
                let last_row = (len2 - 1) / cols;
                return s2 + (last_row * cols + col).min(len2 - 1);
            }
            i
        } else {
            i
        }
    }
}

// ── Thumbnail resampling ─────────────────────────────────────────────────────

/// Light checkerboard behind transparent pixels (thumbnails are opaque).
fn checker(x: u32, y: u32) -> u32 {
    if ((x / 8) + (y / 8)) & 1 == 0 { 0xFFFFFF } else { 0xE4E6EA }
}

/// The centre square of a `sw`×`sh` `0xAARRGGBB` image, resampled to
/// `out`×`out` opaque pixels (alpha composited over a checkerboard). Each
/// output pixel averages up to 4×4 samples spread over its source box —
/// cheap on huge photos, still free of the aliasing of point sampling.
pub fn square_thumb(src: &[u32], sw: u32, sh: u32, out: u32) -> Vec<u32> {
    let mut dst = alloc::vec![0xFF00_0000u32; (out * out) as usize];
    if sw == 0 || sh == 0 || out == 0 || src.len() < (sw as usize) * (sh as usize) {
        return dst;
    }
    let side = sw.min(sh) as u64;
    let (ox, oy) = (((sw as u64) - side) / 2, ((sh as u64) - side) / 2);
    let o = out as u64;
    // Samples per axis (1..4) from the shrink ratio.
    let n = ((side + o - 1) / o).clamp(1, 4);
    for y in 0..o {
        let (by0, by1) = (y * side / o, ((y + 1) * side / o).max(y * side / o + 1));
        for x in 0..o {
            let (bx0, bx1) = (x * side / o, ((x + 1) * side / o).max(x * side / o + 1));
            let (mut r, mut g, mut b, mut cnt) = (0u64, 0u64, 0u64, 0u64);
            for sy in 0..n {
                let py = (oy + by0 + (2 * sy + 1) * (by1 - by0) / (2 * n)).min(sh as u64 - 1);
                let row = (py * sw as u64) as usize;
                for sx in 0..n {
                    let px = (ox + bx0 + (2 * sx + 1) * (bx1 - bx0) / (2 * n)).min(sw as u64 - 1);
                    let p = src[row + px as usize];
                    let a = (p >> 24) as u64;
                    let (pr, pg, pb) = (((p >> 16) & 0xFF) as u64, ((p >> 8) & 0xFF) as u64, (p & 0xFF) as u64);
                    if a == 255 {
                        r += pr;
                        g += pg;
                        b += pb;
                    } else {
                        let bg = checker(x as u32, y as u32) as u64;
                        let (br, bgc, bb) = ((bg >> 16) & 0xFF, (bg >> 8) & 0xFF, bg & 0xFF);
                        r += (pr * a + br * (255 - a)) / 255;
                        g += (pg * a + bgc * (255 - a)) / 255;
                        b += (pb * a + bb * (255 - a)) / 255;
                    }
                    cnt += 1;
                }
            }
            dst[(y * o + x) as usize] = 0xFF00_0000 | (((r / cnt) as u32) << 16) | (((g / cnt) as u32) << 8) | (b / cnt) as u32;
        }
    }
    dst
}

/// Rotate a `w`×`h` pixel buffer 90° (clockwise when `cw`). Returns the
/// new buffer (its size is `h`×`w`).
pub fn rotate90(px: &[u32], w: u32, h: u32, cw: bool) -> Vec<u32> {
    let (w, h) = (w as usize, h as usize);
    let mut out = alloc::vec![0u32; w * h];
    if px.len() < w * h {
        return out;
    }
    for y in 0..h {
        for x in 0..w {
            // New image is h wide, w tall.
            let (nx, ny) = if cw { (h - 1 - y, x) } else { (y, w - 1 - x) };
            out[ny * h + nx] = px[y * w + x];
        }
    }
    out
}
