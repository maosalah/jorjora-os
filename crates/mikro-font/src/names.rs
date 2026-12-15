//! `name` table reader: family / style names for the font manager.
//!
//! Prefers the typographic names (IDs 16/17) over the legacy RIBBI ones (1/2),
//! and Windows-Unicode (UTF-16BE) English records over Mac-Roman ones.

use alloc::string::String;

#[inline]
fn be16(d: &[u8], o: usize) -> u16 {
    if o + 2 > d.len() {
        return 0;
    }
    ((d[o] as u16) << 8) | d[o + 1] as u16
}

/// Look up name record `id`, decoded to a `String`. `None` if absent.
pub fn get(name: &[u8], id: u16) -> Option<String> {
    let count = be16(name, 2) as usize;
    let storage = be16(name, 4) as usize;
    // (score, offset, len, utf16) of the best candidate so far.
    let mut best: Option<(u8, usize, usize, bool)> = None;
    for i in 0..count {
        let r = 6 + i * 12;
        if r + 12 > name.len() {
            break;
        }
        if be16(name, r + 6) != id {
            continue;
        }
        let (plat, enc, lang) = (be16(name, r), be16(name, r + 2), be16(name, r + 4));
        let len = be16(name, r + 8) as usize;
        let off = storage + be16(name, r + 10) as usize;
        if off + len > name.len() {
            continue;
        }
        let (score, utf16) = match (plat, enc) {
            (3, 1) | (3, 10) if lang == 0x0409 => (4, true),
            (3, 1) | (3, 10) => (3, true),
            (0, _) => (2, true),
            (1, 0) => (1, false),
            _ => continue,
        };
        if best.map(|b| score > b.0).unwrap_or(true) {
            best = Some((score, off, len, utf16));
        }
    }
    let (_, off, len, utf16) = best?;
    let raw = &name[off..off + len];
    let mut s = String::new();
    if utf16 {
        let units = raw.chunks_exact(2).map(|c| ((c[0] as u16) << 8) | c[1] as u16);
        for ch in core::char::decode_utf16(units) {
            s.push(ch.unwrap_or('\u{FFFD}'));
        }
    } else {
        for &b in raw {
            s.push(if b < 0x80 { b as char } else { '?' });
        }
    }
    Some(s)
}

/// (family, style) — e.g. ("Noto Sans", "Bold"). Falls back to "Unknown" /
/// "Regular" when the table lacks the records.
pub fn family_style(name: &[u8]) -> (String, String) {
    let family = get(name, 16).or_else(|| get(name, 1)).unwrap_or_else(|| String::from("Unknown"));
    let style = get(name, 17).or_else(|| get(name, 2)).unwrap_or_else(|| String::from("Regular"));
    (family, style)
}

/// Rough weight class (100..900) inferred from a style name.
pub fn weight_from_style(style: &str) -> u16 {
    let s = style.as_bytes();
    let has = |w: &str| {
        let w = w.as_bytes();
        s.windows(w.len()).any(|x| x.eq_ignore_ascii_case(w))
    };
    if has("thin") || has("hairline") {
        100
    } else if has("extralight") || has("ultralight") {
        200
    } else if has("semibold") || has("demibold") {
        600
    } else if has("extrabold") || has("ultrabold") {
        800
    } else if has("black") || has("heavy") {
        900
    } else if has("light") {
        300
    } else if has("medium") {
        500
    } else if has("bold") {
        700
    } else {
        400
    }
}

/// Does the style name denote an italic/oblique face?
pub fn is_italic_style(style: &str) -> bool {
    let s = style.as_bytes();
    ["italic", "oblique"].iter().any(|w| s.windows(w.len()).any(|x| x.eq_ignore_ascii_case(w.as_bytes())))
}

/// Locate the `name` table in a TrueType/OpenType file from its table
/// directory: `(offset, length)`. Needs only the first `12 + 16·numTables`
/// bytes, so a font manager can stream just as much of the file as it needs.
pub fn name_table_span(font: &[u8]) -> Option<(usize, usize)> {
    if font.len() < 12 {
        return None;
    }
    let n = be16(font, 4) as usize;
    for i in 0..n.min(256) {
        let o = 12 + i * 16;
        if o + 16 > font.len() {
            return None;
        }
        if &font[o..o + 4] == b"name" {
            let rd = |p: usize| ((font[p] as usize) << 24) | ((font[p + 1] as usize) << 16) | ((font[p + 2] as usize) << 8) | font[p + 3] as usize;
            return Some((rd(o + 8), rd(o + 12)));
        }
    }
    None
}

/// (family, style) straight from (a prefix of) the font file bytes.
pub fn family_style_of_font(font: &[u8]) -> Option<(String, String)> {
    let (off, len) = name_table_span(font)?;
    let t = font.get(off..off.checked_add(len)?)?;
    Some(family_style(t))
}
