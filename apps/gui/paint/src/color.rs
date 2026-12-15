//! Pure colour helpers for the editor's colour picker: HSV ↔ RGB in integer
//! math and hex parsing / formatting. Also compiled by the host test crate.

#![allow(dead_code)]

use alloc::string::String;

/// Hue range: 0..HUE_MAX (six 256-step sextants).
pub const HUE_MAX: u32 = 1536;

/// HSV (h 0..1536, s 0..255, v 0..255) → `0x00RRGGBB`.
pub fn hsv_to_rgb(h: u32, s: u32, v: u32) -> u32 {
    let h = h % HUE_MAX;
    let (s, v) = (s.min(255), v.min(255));
    let sext = h / 256;
    let f = h % 256; // position inside the sextant
    let p = v * (255 - s) / 255;
    let q = v * (255 * 256 - s * f) / (255 * 256);
    let t = v * (255 * 256 - s * (256 - f)) / (255 * 256);
    let (r, g, b) = match sext {
        0 => (v, t, p),
        1 => (q, v, p),
        2 => (p, v, t),
        3 => (p, q, v),
        4 => (t, p, v),
        _ => (v, p, q),
    };
    (r << 16) | (g << 8) | b
}

/// `0x..RRGGBB` → HSV (h 0..1536, s 0..255, v 0..255). Grey keeps hue 0.
pub fn rgb_to_hsv(c: u32) -> (u32, u32, u32) {
    let (r, g, b) = ((c >> 16) & 0xFF, (c >> 8) & 0xFF, c & 0xFF);
    let max = r.max(g).max(b);
    let min = r.min(g).min(b);
    let v = max;
    if max == 0 || max == min {
        return (0, 0, v);
    }
    let d = max - min;
    let s = d * 255 / max;
    let (base, num, neg) = if max == r {
        if g >= b { (0, g - b, false) } else { (HUE_MAX, b - g, true) }
    } else if max == g {
        if b >= r { (512, b - r, false) } else { (512, r - b, true) }
    } else if r >= g {
        (1024, r - g, false)
    } else {
        (1024, g - r, true)
    };
    let off = num * 256 / d;
    let h = if neg { base - off } else { base + off };
    (h % HUE_MAX, s, v)
}

/// Parse `#RGB`, `#RRGGBB` or `#RRGGBBAA` (the `#` optional) → `0xAARRGGBB`.
pub fn parse_hex(s: &str) -> Option<u32> {
    let t = s.trim();
    let t = t.strip_prefix('#').unwrap_or(t);
    if !t.bytes().all(|b| b.is_ascii_hexdigit()) {
        return None;
    }
    let v = u32::from_str_radix(t, 16).ok();
    match t.len() {
        3 => {
            let v = v?;
            let (r, g, b) = ((v >> 8) & 0xF, (v >> 4) & 0xF, v & 0xF);
            Some(0xFF00_0000 | (r * 17) << 16 | (g * 17) << 8 | (b * 17))
        }
        6 => Some(0xFF00_0000 | v?),
        8 => {
            let v = v?;
            Some((v >> 8) | (v << 24))
        }
        _ => None,
    }
}

/// `0xAARRGGBB` → `#RRGGBB` (opaque) or `#RRGGBBAA`.
pub fn format_hex(c: u32) -> String {
    let a = c >> 24;
    if a == 255 {
        alloc::format!("#{:06X}", c & 0xFF_FFFF)
    } else {
        alloc::format!("#{:06X}{:02X}", c & 0xFF_FFFF, a)
    }
}
