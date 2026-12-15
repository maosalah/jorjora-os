//! Font manager: enumerate the installed fonts with their family / style
//! names (read from each file's `name` table — only the table directory and
//! the `name` table are read, not the whole font).

use alloc::string::String;
use alloc::vec;
use alloc::vec::Vec;

use crate::sys;
use mikro_font::names;

/// Where the system fonts live.
pub const FONT_DIR: &str = "/etc/system/assets/fonts";

/// One installed font face.
#[derive(Clone, Debug)]
pub struct FontInfo {
    /// Absolute path (no NUL).
    pub path: String,
    pub family: String,
    pub style: String,
    /// 100..900 (inferred from the style name).
    pub weight: u16,
    pub italic: bool,
    pub size: u64,
}

impl FontInfo {
    /// Path with a trailing NUL, ready for `sys::read_file_all`.
    pub fn c_path(&self) -> Vec<u8> {
        let mut p = Vec::with_capacity(self.path.len() + 1);
        p.extend_from_slice(self.path.as_bytes());
        p.push(0);
        p
    }
    /// "Noto Sans Bold".
    pub fn display_name(&self) -> String {
        if self.style.eq_ignore_ascii_case("regular") {
            self.family.clone()
        } else {
            alloc::format!("{} {}", self.family, self.style)
        }
    }
}

/// Read `len` bytes at `off` from an open fd (seek + read loop).
fn read_at(fd: i64, off: usize, len: usize) -> Option<Vec<u8>> {
    if sys::seek(fd, off as i64, 0) < 0 {
        return None;
    }
    let mut out = vec![0u8; len];
    let mut got = 0;
    while got < len {
        let n = sys::read(fd, &mut out[got..]);
        if n <= 0 {
            return None;
        }
        got += n as usize;
    }
    Some(out)
}

/// Family/style of the font file at `path` (NUL-terminated).
pub fn probe(path: &[u8]) -> Option<(String, String)> {
    let fd = sys::open(path, sys::O_RDONLY, 0);
    if fd < 0 {
        return None;
    }
    let res = (|| {
        let head = read_at(fd, 0, 12)?;
        let n = ((head[4] as usize) << 8) | head[5] as usize;
        let dir = read_at(fd, 0, 12 + 16 * n.min(256))?;
        let (off, len) = names::name_table_span(&dir)?;
        if len == 0 || len > 1 << 20 {
            return None;
        }
        let table = read_at(fd, off, len)?;
        Some(names::family_style(&table))
    })();
    sys::close(fd);
    res
}

/// Every `.ttf`/`.otf` in [`FONT_DIR`], sorted by family then weight.
pub fn list_fonts() -> Vec<FontInfo> {
    let mut dir = Vec::with_capacity(FONT_DIR.len() + 1);
    dir.extend_from_slice(FONT_DIR.as_bytes());
    dir.push(0);
    let mut out = Vec::new();
    for idx in 0..1024u64 {
        let mut de = sys::DirEntry::zeroed();
        if sys::readdir(&dir, idx, &mut de) <= 0 {
            break;
        }
        if de.is_dir() {
            continue;
        }
        let name = de.name_str();
        let lower: String = name.chars().map(|c| c.to_ascii_lowercase()).collect();
        if !(lower.ends_with(".ttf") || lower.ends_with(".otf")) {
            continue;
        }
        let path = alloc::format!("{}/{}", FONT_DIR, name);
        let mut cpath = Vec::from(path.as_bytes());
        cpath.push(0);
        let (family, style) = probe(&cpath).unwrap_or_else(|| (String::from(name.trim_end_matches(".ttf")), String::from("Regular")));
        out.push(FontInfo {
            weight: names::weight_from_style(&style),
            italic: names::is_italic_style(&style),
            family,
            style,
            path,
            size: de.size,
        });
    }
    out.sort_by(|a, b| a.family.cmp(&b.family).then(a.weight.cmp(&b.weight)).then(a.italic.cmp(&b.italic)));
    out
}

/// The distinct family names among the installed fonts.
pub fn families() -> Vec<String> {
    let mut f: Vec<String> = list_fonts().into_iter().map(|i| i.family).collect();
    f.dedup();
    f
}

/// Best installed face for `family` at `weight` (nearest weight, upright
/// preferred unless `italic`).
pub fn find(family: &str, weight: u16, italic: bool) -> Option<FontInfo> {
    list_fonts()
        .into_iter()
        .filter(|f| f.family.eq_ignore_ascii_case(family))
        .min_by_key(|f| (f.weight as i32 - weight as i32).unsigned_abs() + if f.italic != italic { 1000 } else { 0 })
}
