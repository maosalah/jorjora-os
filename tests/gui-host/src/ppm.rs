//! Minimal binary PPM (P6, maxval 255) reader/writer for `0x00RRGGBB` pixels.

use std::path::Path;

pub struct Image {
    pub w: u32,
    pub h: u32,
    /// `0x00RRGGBB`, row-major.
    pub px: Vec<u32>,
}

pub fn encode(w: u32, h: u32, px: &[u32]) -> Vec<u8> {
    assert_eq!(px.len(), (w * h) as usize, "pixel count != w*h");
    let mut out = format!("P6\n{w} {h}\n255\n").into_bytes();
    out.reserve(px.len() * 3);
    for &p in px {
        out.extend_from_slice(&[(p >> 16) as u8, (p >> 8) as u8, p as u8]);
    }
    out
}

pub fn write(path: &Path, w: u32, h: u32, px: &[u32]) -> std::io::Result<()> {
    if let Some(d) = path.parent() {
        std::fs::create_dir_all(d)?;
    }
    std::fs::write(path, encode(w, h, px))
}

/// Parse a P6 file (comments allowed in the header).
pub fn decode(data: &[u8]) -> Result<Image, String> {
    let mut pos = 0usize;
    let mut fields: Vec<u32> = Vec::new();
    let magic = data.get(..2).ok_or("truncated header")?;
    if magic != b"P6" {
        return Err("not a binary PPM (P6)".into());
    }
    pos += 2;
    while fields.len() < 3 {
        // skip whitespace and comments
        loop {
            match data.get(pos) {
                Some(b'#') => {
                    while data.get(pos).map_or(false, |&c| c != b'\n') {
                        pos += 1;
                    }
                }
                Some(c) if c.is_ascii_whitespace() => pos += 1,
                Some(_) => break,
                None => return Err("truncated header".into()),
            }
        }
        let start = pos;
        while data.get(pos).map_or(false, |c| c.is_ascii_digit()) {
            pos += 1;
        }
        let s = std::str::from_utf8(&data[start..pos]).map_err(|e| e.to_string())?;
        fields.push(s.parse().map_err(|_| format!("bad header field {s:?}"))?);
    }
    pos += 1; // single whitespace byte after maxval
    let (w, h, maxval) = (fields[0], fields[1], fields[2]);
    if maxval != 255 {
        return Err(format!("unsupported maxval {maxval}"));
    }
    let n = (w as usize) * (h as usize);
    let body = data.get(pos..pos + n * 3).ok_or("truncated pixel data")?;
    let px = body.chunks_exact(3).map(|c| (c[0] as u32) << 16 | (c[1] as u32) << 8 | c[2] as u32).collect();
    Ok(Image { w, h, px })
}

pub fn read(path: &Path) -> Result<Image, String> {
    decode(&std::fs::read(path).map_err(|e| format!("{}: {e}", path.display()))?)
}
