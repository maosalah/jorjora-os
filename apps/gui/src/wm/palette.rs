//! Shell-chrome palette with a light and a dark variant.
//!
//! The colours used to be `const`s; they are now tiny functions keyed off one
//! process-wide flag (`set_dark`), so Settings → Theme / quick settings can flip
//! the whole shell (dock, tray, popups, menus, launcher, title bars, the
//! in-process Settings window) at runtime. Names are kept identical to the old
//! constants so call sites only gained `()`.

#![allow(non_snake_case)]

use core::sync::atomic::{AtomicBool, Ordering};

use crate::widget::Theme;

static DARK: AtomicBool = AtomicBool::new(false);

/// Switch the shell between the light (default) and dark palette.
pub fn set_dark(on: bool) {
    DARK.store(on, Ordering::Relaxed);
}

pub fn is_dark() -> bool {
    DARK.load(Ordering::Relaxed)
}

#[inline]
fn pick(light: u32, dark: u32) -> u32 {
    if is_dark() { dark } else { light }
}

// Shelf (dock + tray) glass.
pub fn SHELF_GLASS() -> u32 { pick(0xC8FCFCFF, 0xC81C1F29) }
pub fn SHELF_GLASS_HOVER() -> u32 { pick(0xE6FFFFFF, 0xE6262A36) }
pub fn PANEL_GLASS() -> u32 { pick(0xF2FBFBFE, 0xF224272F) }
// Tray flyouts / popup cards.
pub fn POP_BG() -> u32 { pick(0xFCFCFE, 0x23262F) }
pub fn POP_BORDER() -> u32 { pick(0xE3E5EC, 0x3A3E4B) }
pub fn POP_DIVIDER() -> u32 { pick(0xECEEF3, 0x343844) }
pub fn BTN_SECONDARY() -> u32 { pick(0xEEF0F5, 0x343845) }
pub fn TRACK_BG() -> u32 { pick(0xE3E6EE, 0x3C4050) }
pub fn SHELF_BG() -> u32 { pick(0xF2F3F7, 0x2A2D38) }
pub fn SHELF_HOVER() -> u32 { pick(0xE6E7EE, 0x363A47) }
pub fn SHELF_TEXT() -> u32 { pick(0x2B2D3A, 0xE8EAF1) }
pub fn SHELF_DIM() -> u32 { pick(0x83869A, 0x959AAD) }
pub fn SHELF_ICON() -> u32 { pick(0x4E5163, 0xCDD0DC) }
// Window chrome.
pub fn WIN_BODY() -> u32 { pick(0xF7F8FB, 0x1F222B) }
pub fn WIN_TITLEBAR() -> u32 { pick(0xC2FAFBFE, 0xF0262A35) }
pub fn WIN_BORDER_FOCUS() -> u32 { pick(0xCFD2DE, 0x444857) }
pub fn WIN_BORDER_DIM() -> u32 { pick(0xE2E4EC, 0x353946) }
pub fn WIN_HAIRLINE() -> u32 { pick(0xECEEF4, 0x30333E) }
pub fn WIN_TITLE_TEXT() -> u32 { pick(0x2B2D3A, 0xE8EAF1) }
pub fn WIN_TITLE_DIM() -> u32 { pick(0x9A9DB0, 0x7F8496) }
pub fn WIN_CTRL_GLYPH() -> u32 { pick(0x55586B, 0xC9CCD8) }
pub fn WIN_CTRL_DIM() -> u32 { pick(0xAEB1C2, 0x6E7385) }
pub fn WIN_CTRL_HOVER() -> u32 { pick(0xE9EAF1, 0x3A3E4C) }
/// The window-control capsule (blended over the title bar).
pub fn WIN_CTRL_CAPSULE() -> u32 { pick(0x16_1C2340, 0x1E_FFFFFF) }
pub fn WIN_CTRL_CAPSULE_DIM() -> u32 { pick(0x0C_1C2340, 0x10_FFFFFF) }
// Title-bar tab pills.
pub fn TITLE_TAB_ACTIVE() -> u32 { pick(0xF6FFFFFF, 0xF03A3E4C) }
pub fn TITLE_TAB_INACTIVE() -> u32 { pick(0x4AFFFFFF, 0x4A5A5F70) }
pub fn TITLE_TAB_FG() -> u32 { pick(0x2B2D3A, 0xE8EAF1) }
pub fn TITLE_TAB_DIM() -> u32 { pick(0x6F7385, 0x9AA0B2) }
// Settings cards.
pub fn CARD_BG() -> u32 { pick(0xF4F5F9, 0x2A2D37) }
pub fn CARD_BORDER() -> u32 { pick(0xE3E5EC, 0x3A3E4B) }
/// Off-state switch track / disabled fills.
pub fn TOGGLE_OFF() -> u32 { pick(0xD5D9E4, 0x474B5A) }
/// Dimmed day numbers (adjacent months) in the calendar.
pub fn CAL_FADED() -> u32 { pick(0xC3C6D2, 0x5A5E6E) }
/// Launcher frost wash over the blurred desktop.
pub fn LAUNCHER_WASH() -> u32 { pick(0x80FFFFFF, 0x9A14161D) }
pub fn LAUNCHER_FLAT() -> u32 { pick(0xE8F2F2F6, 0xEA181A21) }
pub fn LAUNCHER_SEARCH() -> u32 { pick(0xF2FFFFFF, 0xF22A2D38) }
pub fn LAUNCHER_HOVER() -> u32 { pick(0x8CFFFFFF, 0x50FFFFFF) }
pub fn LAUNCHER_PICK() -> u32 { pick(0x59FFFFFF, 0x30FFFFFF) }
/// Base the launcher's app-icon discs mix their brand colour into.
pub fn ICON_DISC_BASE() -> u32 { pick(0xFFFFFF, 0x2E3240) }

/// The widget-toolkit theme matching the palette (in-process windows such as
/// Settings, About and Clipboard draw with it).
pub fn theme() -> Theme {
    let mut t = Theme::light();
    if is_dark() {
        t.fg = 0xE8EAF1;
        t.muted = 0x9AA0B2;
        t.panel = 0x1F222B;
        t.border = 0x3A3E4B;
        t.button = 0x2C303B;
        t.button_hover = 0x363A47;
        t.button_press = 0x424757;
    }
    t
}
