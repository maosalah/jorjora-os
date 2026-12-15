//! Terminal configuration persisted to `/etc/terminal.conf`.
//!
//! A tiny `key=value` text format (one per line) shared by the terminal (which
//! loads it at launch and re-reads it to apply live changes) and the standalone
//! settings window (which writes it). Keeping it text means it's inspectable and
//! editable with `cat`/`edit`, and forward-compatible: unknown keys are ignored
//! and missing keys fall back to the defaults below.

use alloc::string::String;
use alloc::vec::Vec;

use crate::sys;

pub const CONFIG_PATH: &[u8] = b"/etc/terminal.conf\0";

/// Cursor rendering style (index matches the settings-window radio group).
pub const CURSOR_BLOCK: u8 = 0;
pub const CURSOR_UNDERLINE: u8 = 1;
pub const CURSOR_BAR: u8 = 2;

/// The full set of user-tunable terminal appearance settings.
/// Terminal theme that follows the system light / dark appearance.
pub const THEME_AUTO: u8 = 9;

#[derive(Clone, Copy, PartialEq, Eq)]
pub struct TermConfig {
    pub theme: u8,  // index into terminal_view THEMES (0..4), or THEME_AUTO
    pub font: u8,   // index into the terminal's FONT_PATHS (0..3; 0 = JetBrains Mono)
    pub size: u8,   // index into SIZES (0..3)
    pub cursor: u8, // CURSOR_* style
    pub blink: bool,
    pub opacity: u8, // index into OPACITY_ALPHA (0 = opaque)
}

/// Background opacity levels the terminal window can composite at (the
/// wallpaper shows through below 255), and their Preferences labels.
pub const OPACITY_ALPHA: [u8; 4] = [255, 0xF2, 0xD9, 0xBF];
pub const OPACITY_NAMES: [&str; 4] = ["Opaque", "95%", "85%", "75%"];

impl Default for TermConfig {
    fn default() -> Self {
        TermConfig { theme: THEME_AUTO, font: 0, size: 1, cursor: CURSOR_BLOCK, blink: true, opacity: 0 }
    }
}

impl TermConfig {
    /// Load the config from `/etc/terminal.conf`, falling back to defaults for any
    /// missing/invalid keys (and entirely if the file does not yet exist).
    pub fn load() -> TermConfig {
        let mut cfg = TermConfig::default();
        let Some(bytes) = sys::read_file(CONFIG_PATH) else {
            return cfg;
        };
        let text = String::from_utf8_lossy(&bytes);
        for line in text.lines() {
            let line = line.trim();
            if line.is_empty() || line.starts_with('#') {
                continue;
            }
            let Some((key, val)) = line.split_once('=') else {
                continue;
            };
            let (key, val) = (key.trim(), val.trim());
            match key {
                "theme" => {
                    let v: u8 = val.parse().unwrap_or(cfg.theme);
                    cfg.theme = if v <= 4 || v == THEME_AUTO { v } else { THEME_AUTO };
                }
                "font" => cfg.font = val.parse().unwrap_or(cfg.font).min(3),
                "opacity" => cfg.opacity = val.parse().unwrap_or(cfg.opacity).min(3),
                "size" => cfg.size = val.parse().unwrap_or(cfg.size).min(3),
                "cursor" => cfg.cursor = val.parse().unwrap_or(cfg.cursor).min(2),
                "blink" => cfg.blink = val != "0" && val != "false",
                _ => {}
            }
        }
        cfg
    }

    /// Serialize and write the config to `/etc/terminal.conf`. Returns success.
    pub fn save(&self) -> bool {
        let mut s = String::new();
        push_kv(&mut s, "theme", self.theme as u64);
        push_kv(&mut s, "font", self.font as u64);
        push_kv(&mut s, "size", self.size as u64);
        push_kv(&mut s, "cursor", self.cursor as u64);
        push_kv(&mut s, "blink", self.blink as u64);
        push_kv(&mut s, "opacity", self.opacity as u64);
        sys::write_file(CONFIG_PATH, s.as_bytes())
    }
}

fn push_kv(s: &mut String, key: &str, val: u64) {
    s.push_str(key);
    s.push('=');
    // u64 → decimal without `format!` to keep this allocation-light.
    let mut digits = [0u8; 20];
    let mut i = digits.len();
    let mut v = val;
    if v == 0 {
        i -= 1;
        digits[i] = b'0';
    }
    while v > 0 {
        i -= 1;
        digits[i] = b'0' + (v % 10) as u8;
        v /= 10;
    }
    let mut tmp = Vec::new();
    tmp.extend_from_slice(&digits[i..]);
    s.push_str(&String::from_utf8_lossy(&tmp));
    s.push('\n');
}
