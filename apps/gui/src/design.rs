//! Design tokens — the single source of truth for the GUI's visual language.
//!
//! Everything visual (windows, dock, menu, widgets, icons) reads its colors,
//! spacing, corner radii, type sizes and elevation from here, so the look stays
//! consistent and can be re-themed in one place. This is the "design system"
//! layer that sits between the raw render primitives (`canvas.rs`) and the shell
//! / toolkit that compose the UI.

#![allow(dead_code)]

/// Color palette. Opaque colors are `0x00RRGGBB`; the renderer adds alpha.
pub mod color {
    // Desktop background gradient.
    pub const BG_TOP: (u8, u8, u8) = (15, 19, 32);
    pub const BG_BOT: (u8, u8, u8) = (7, 9, 16);

    // Dark chrome surfaces.
    pub const SURFACE: u32 = 0x141926; // window frame / dock / menu
    pub const SURFACE_HI: u32 = 0x1E2433; // raised tint (title, tiles)
    pub const BORDER: u32 = 0x2A3142; // hairlines on dark
    pub const HAIRLINE: u32 = 0x0E1119; // separators

    // Light content surfaces.
    pub const CLIENT: u32 = 0xF7F8FB; // window client area
    pub const CLIENT_ALT: u32 = 0xEDEFF5;

    // Text.
    pub const TEXT: u32 = 0x1B2230; // on light client
    pub const TEXT_MUTED: u32 = 0x6A7286;
    pub const TEXT_ON_DARK: u32 = 0xEAEFF8; // on dark chrome
    pub const TEXT_DIM: u32 = 0x99A3BA;

    // Brand + accents.
    pub const ACCENT: u32 = 0x5B8CFF;
    pub const BRAND: u32 = 0x7DECEC;

    // ── Runtime theme accent ──────────────────────────────────────────────
    // The user-selectable "theme" color (Settings → Theme): the desktop shell
    // chrome (dock, tray, menu, window controls) and the generic widget
    // toolkit's `Theme::light().accent` both read this instead of a fixed
    // constant, so picking a preset in Settings actually recolors the OS —
    // not the same thing as the `ACCENT` constant above, which is one
    // specific window's own brand tint (About/Clipboard), unrelated to theme.
    use core::sync::atomic::{AtomicU32, Ordering};
    static ACCENT_RUNTIME: AtomicU32 = AtomicU32::new(0x6E56E8); // brand purple, the historical default
    pub fn accent() -> u32 {
        ACCENT_RUNTIME.load(Ordering::Relaxed)
    }
    pub fn set_accent(rgb: u32) {
        ACCENT_RUNTIME.store(rgb & 0x00FF_FFFF, Ordering::Relaxed);
    }

    /// Curated Settings → Theme presets: (swatch color, label). Indexed by
    /// `DesktopConfig::accent_idx`; out-of-range indices clamp to the last
    /// entry so a corrupted/garbage persisted value degrades safely.
    pub const ACCENT_PRESETS: [(u32, &str); 5] = [
        (0x6E56E8, "Violet"),
        (0x5B8CFF, "Blue"),
        (0x3FCB8E, "Green"),
        (0xE0568F, "Pink"),
        (0xE68A3C, "Orange"),
    ];
    pub fn accent_preset(idx: u8) -> u32 {
        ACCENT_PRESETS[(idx as usize).min(ACCENT_PRESETS.len() - 1)].0
    }

    // Semantic / window controls.
    pub const CLOSE: u32 = 0xFF5F6E;
    pub const MAX: u32 = 0x3FCB8E;
    pub const MIN: u32 = 0xFFBE3D;

    // ── Modern light window chrome (gradient-bordered card) ──────────────────
    /// Diagonal border gradient: blue → purple → pink.
    pub const GRAD_A: u32 = 0x5B8CFF;
    pub const GRAD_B: u32 = 0x9D6BE8;
    pub const GRAD_C: u32 = 0xF06A9A;
    pub const CARD: u32 = 0xFFFFFF; // window body
    pub const TITLE_L: u32 = 0xEDF1FF; // title tint left
    pub const TITLE_R: u32 = 0xFCEEF5; // title tint right
    pub const CARD_TEXT: u32 = 0x44465C; // title text on light
    pub const CARD_MUTED: u32 = 0x9A9CB4;
    pub const CARD_HAIRLINE: u32 = 0xECEAF4;
    // Min/Max controls (purple), Close control (red).
    pub const CTRL_P_BG: u32 = 0xF3F2FC;
    pub const CTRL_P_LINE: u32 = 0xCEC6EE;
    pub const CTRL_P_GLYPH: u32 = 0x6B5BD0;
    pub const CTRL_P_HOVER: u32 = 0xE6E1F8;
    pub const CTRL_C_BG: u32 = 0xFCF0F3;
    pub const CTRL_C_LINE: u32 = 0xF2C2CD;
    pub const CTRL_C_GLYPH: u32 = 0xE8506E;
    pub const CTRL_C_HOVER: u32 = 0xFADCE3;
}

/// Corner radii (pixels).
pub mod radius {
    pub const SM: u32 = 4;
    pub const MD: u32 = 8;
    pub const LG: u32 = 12;
    pub const PILL: u32 = 9;
}

/// Spacing scale (pixels).
pub mod space {
    pub const XS: i32 = 4;
    pub const SM: i32 = 8;
    pub const MD: i32 = 12;
    pub const LG: i32 = 16;
    pub const XL: i32 = 24;
}

/// Text sizes, expressed as the `scale` multiplier of the 8px base cell used by
/// the canvas text rasterizer (so 1 = 8px, 2 = 16px, 3 = 24px).
pub mod typo {
    pub const CAPTION: u32 = 1; // 8px  — dock labels, secondary
    pub const BODY: u32 = 2; // 16px — labels, controls
    pub const TITLE: u32 = 2; // 16px — window/brand titles (tracked)
    pub const H1: u32 = 3; // 24px — headings
}

/// A soft drop shadow: vertical offset, spread (blur radius) and edge alpha.
#[derive(Clone, Copy)]
pub struct Shadow {
    pub dy: i32,
    pub spread: i32,
    pub alpha: u32,
}

pub mod elevation {
    use super::Shadow;
    /// Focused window — a faint, wide, diffuse lift offset downward (low alpha so
    /// it never bands or darkens an overlapped window).
    pub const WINDOW: Shadow = Shadow { dy: 14, spread: 30, alpha: 0x26 };
    /// Unfocused window — barely-there.
    pub const WINDOW_FLAT: Shadow = Shadow { dy: 8, spread: 22, alpha: 0x14 };
    /// Dock / floating bars.
    pub const BAR: Shadow = Shadow { dy: 3, spread: 22, alpha: 0x22 };
}

/// Linearly mix two `0x00RRGGBB` colors; `t` is 0..255 (0 = a, 255 = b).
#[inline]
pub fn mix(a: u32, b: u32, t: u32) -> u32 {
    let t = t.min(255);
    let it = 255 - t;
    let ch = |sh: u32| (((a >> sh) & 0xff) * it + ((b >> sh) & 0xff) * t) / 255;
    (ch(16) << 16) | (ch(8) << 8) | ch(0)
}

/// Scale each channel of `c` by `pct` percent (clamped).
#[inline]
pub fn shade(c: u32, pct: u32) -> u32 {
    let s = |sh: u32| ((((c >> sh) & 0xff) * pct / 100).min(255)) << sh;
    s(16) | s(8) | s(0)
}

/// Split a `0x00RRGGBB` color into an `(r, g, b)` tuple.
#[inline]
pub fn rgb(c: u32) -> (u8, u8, u8) {
    (((c >> 16) & 0xff) as u8, ((c >> 8) & 0xff) as u8, (c & 0xff) as u8)
}
