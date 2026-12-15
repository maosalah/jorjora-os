//! Terminal color themes (the 16-entry ANSI palette + UI accents) and the
//! SGR extended-color folding helpers (xterm-256 / 24-bit RGB → 16 slots).

use super::Style;

/// A terminal color theme: window bg/fg, UI accents, and the 16-entry ANSI
/// palette (0–7 normal, 8–15 bright) used to resolve per-character SGR colors.
#[derive(Clone, Copy)]
pub(super) struct TermTheme {
    /// Internal name (stable; config and debugging).
    pub(super) name: &'static str,
    /// Catalog key of the displayed name.
    pub(super) label: &'static str,
    pub(super) bg: u32,
    pub(super) fg: u32,
    pub(super) prompt: u32,
    pub(super) cursor: u32,
    pub(super) dim: u32,
    pub(super) run: u32,
    pub(super) panel: u32,
    pub(super) accent: u32,
    pub(super) palette: [u32; 16],
}

pub(super) const THEMES: [TermTheme; 5] = [
    // 0 — Dark (One-Dark-ish), the default.
    TermTheme {
        name: "Dark",
        label: "term.theme.dark",
        bg: 0x10131C,
        fg: 0xCAD3E6,
        prompt: 0x9D8CFF, // lavender prompt (matches the desktop accent family)
        cursor: 0x6FE0A0,
        dim: 0x6A7488,
        run: 0xE6B45C,
        panel: 0x1B2030,
        accent: 0x8B7BE8,
        palette: [
            0x4B5263, 0xFF5C57, 0x5AF78E, 0xF3F99D, 0x57C7FF, 0xFF6AC1, 0x9AEDFE, 0xCAD3E6,
            0x686C7A, 0xFF6E67, 0x70FFA0, 0xFFFFA8, 0x6FD3FF, 0xFF82CF, 0xB5F4FF, 0xFFFFFF,
        ],
    },
    // 1 — Light.
    TermTheme {
        name: "Light",
        label: "term.theme.light",
        bg: 0xF6F7F9,
        fg: 0x2B2F3A,
        prompt: 0x1A7F4B,
        cursor: 0x2B6FE0,
        dim: 0x9098A6,
        run: 0xB5710E,
        panel: 0xE7EAF0,
        accent: 0x5B4BD8,
        palette: [
            0x2B2F3A, 0xC4313B, 0x2E8B3D, 0xB5710E, 0x2667C9, 0x9333A8, 0x1597A6, 0x4A4F5C,
            0x6B7280, 0xD0454F, 0x3FA050, 0xCC8A26, 0x3A7BDE, 0xA94EC0, 0x27ABBA, 0x111318,
        ],
    },
    // 2 — Solarized Dark.
    TermTheme {
        name: "Solar",
        label: "term.theme.solar",
        bg: 0x002B36,
        fg: 0x93A1A1,
        prompt: 0x859900,
        cursor: 0x2AA198,
        dim: 0x586E75,
        run: 0xB58900,
        panel: 0x073642,
        accent: 0x6C71C4,
        palette: [
            0x073642, 0xDC322F, 0x859900, 0xB58900, 0x268BD2, 0xD33682, 0x2AA198, 0xEEE8D5,
            0x586E75, 0xCB4B16, 0x93A1A1, 0x657B83, 0x839496, 0x6C71C4, 0x94A1A1, 0xFDF6E3,
        ],
    },
    // 3 — Matrix (green-on-black).
    TermTheme {
        name: "Matrix",
        label: "term.theme.matrix",
        bg: 0x020A02,
        fg: 0x33FF66,
        prompt: 0x7CFF9E,
        cursor: 0x9CFFB6,
        dim: 0x1F7A3A,
        run: 0xB6FFC8,
        panel: 0x062006,
        accent: 0x33FF66,
        palette: [
            0x0A2A0A, 0x55FF77, 0x33FF66, 0x88FF99, 0x22DD55, 0x66FF88, 0x44FF77, 0xCFFFD9,
            0x1F7A3A, 0x7CFF9E, 0x5CFF85, 0xA8FFBC, 0x44EE77, 0x99FFAE, 0x77FF99, 0xFFFFFF,
        ],
    },
    // 4 — Nord (cool arctic blue-grey; the polished new theme).
    TermTheme {
        name: "Nord",
        label: "term.theme.nord",
        bg: 0x2E3440,
        fg: 0xD8DEE9,
        prompt: 0x88C0D0,
        cursor: 0xA3BE8C,
        dim: 0x616E88,
        run: 0xEBCB8B,
        panel: 0x3B4252,
        accent: 0x81A1C1,
        palette: [
            0x3B4252, 0xBF616A, 0xA3BE8C, 0xEBCB8B, 0x81A1C1, 0xB48EAD, 0x88C0D0, 0xE5E9F0,
            0x4C566A, 0xBF616A, 0xA3BE8C, 0xEBCB8B, 0x81A1C1, 0xB48EAD, 0x8FBCBB, 0xECEFF4,
        ],
    },
];

impl TermTheme {
    /// Resolve a cell's `Style` to concrete (fg, bg) pixel colors in this theme,
    /// applying bold→bright promotion and inverse-video swap.
    pub(super) fn resolve(&self, st: Style) -> (u32, u32) {
        let mut fg = match st.fg {
            -1 => self.fg,
            i => {
                let mut i = i as usize;
                if st.bold && i < 8 {
                    i += 8; // bold promotes the 8 normal colors to their bright pair
                }
                self.palette[i.min(15)]
            }
        };
        let mut bg = match st.bg {
            -1 => self.bg,
            i => self.palette[(i as usize).min(15)],
        };
        if st.inverse {
            core::mem::swap(&mut fg, &mut bg);
        }
        (fg, bg)
    }
}

// ── color approximation for extended SGR ──────────────────────────────────────

/// Map an xterm-256 index to the nearest of the 16 base palette slots.
pub(super) fn ansi256_to_16(n: usize) -> i8 {
    if n < 16 {
        return n as i8;
    }
    if n >= 232 {
        // grayscale ramp → black/white/bright-black
        let v = (n - 232) * 255 / 23;
        return if v < 64 { 0 } else if v < 160 { 8 } else { 15 };
    }
    // 6×6×6 color cube
    let c = n - 16;
    let r = (c / 36) % 6;
    let g = (c / 6) % 6;
    let b = c % 6;
    rgb_to_16(r * 51, g * 51, b * 51)
}

/// Fold a 24-bit RGB color to the nearest of the 8 basic ANSI hues (+bright).
pub(super) fn rgb_to_16(r: usize, g: usize, b: usize) -> i8 {
    let hi = 128;
    let br = (r >= hi) as usize;
    let bg = (g >= hi) as usize;
    let bb = (b >= hi) as usize;
    let base = (br | (bg << 1) | (bb << 2)) as i8;
    let bright = r.max(g).max(b) >= 200;
    if bright {
        base + 8
    } else {
        base
    }
}
