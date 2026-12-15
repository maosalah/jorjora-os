//! Graphics / framebuffer / terminal / SHM boundary types.

use crate::static_assert_size;

/// Framebuffer geometry returned by `fb_info`.
#[repr(C)]
#[derive(Debug, Clone, Copy)]
pub struct FbInfo {
    pub width: u32,
    pub height: u32,
    pub pitch: u32, // bytes per scanline
    pub bpp: u32,
}
static_assert_size!(FbInfo, 16);

impl FbInfo {
    pub const fn zeroed() -> Self {
        FbInfo { width: 0, height: 0, pitch: 0, bpp: 0 }
    }
}

/// Input snapshot returned by `input_poll`.
#[repr(C)]
#[derive(Debug, Clone, Copy)]
pub struct InputState {
    pub mouse_x: i32,
    pub mouse_y: i32,
    pub buttons: u32,   // bit0 left, bit1 right, bit2 middle
    pub wheel: i32,     // accumulated scroll delta since last poll (+ = up/away)
    pub modifiers: u32, // bit0 shift, bit1 ctrl, bit2 alt (current keyboard state)
}
static_assert_size!(InputState, 20);

impl InputState {
    pub const fn zeroed() -> Self {
        InputState { mouse_x: 0, mouse_y: 0, buttons: 0, wheel: 0, modifiers: 0 }
    }
    pub fn left(&self) -> bool {
        self.buttons & 1 != 0
    }
    pub fn right(&self) -> bool {
        self.buttons & 2 != 0
    }
    /// Buttons that went DOWN since the previous poll (bit0 left, bit1 right,
    /// bit2 middle) — latched by the kernel so a click shorter than one poll
    /// interval is never lost. See `INPUT_PRESSED_SHIFT`.
    pub fn pressed_edges(&self) -> u32 {
        (self.buttons >> INPUT_PRESSED_SHIFT) & 7
    }
    /// Buttons that went UP since the previous poll (same bit layout).
    pub fn released_edges(&self) -> u32 {
        (self.buttons >> INPUT_RELEASED_SHIFT) & 7
    }
    pub fn shift(&self) -> bool {
        self.modifiers & 1 != 0
    }
    pub fn ctrl(&self) -> bool {
        self.modifiers & 2 != 0
    }
    pub fn alt(&self) -> bool {
        self.modifiers & 4 != 0
    }
}

/// `InputState::buttons` bits 8..10: buttons pressed since the last poll;
/// bits 16..18: buttons released since the last poll (both latched in the
/// kernel's mouse driver and cleared by the poll). Bits 0..2 stay the current
/// level state, so older readers that only test those are unaffected.
pub const INPUT_PRESSED_SHIFT: u32 = 8;
pub const INPUT_RELEASED_SHIFT: u32 = 16;

/// One display mode from `display_modes` (syscall 312).
#[repr(C)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DisplayMode {
    pub width: u32,
    pub height: u32,
    pub refresh_hz: u32, // nominal (virtual displays report 60)
    pub flags: u32,      // DISPLAY_MODE_*
}
static_assert_size!(DisplayMode, 16);

impl DisplayMode {
    pub const fn zeroed() -> Self {
        DisplayMode { width: 0, height: 0, refresh_hz: 0, flags: 0 }
    }
    pub fn is_current(&self) -> bool {
        self.flags & DISPLAY_MODE_CURRENT != 0
    }
    pub fn is_preferred(&self) -> bool {
        self.flags & DISPLAY_MODE_PREFERRED != 0
    }
}
/// The mode the scanout is using right now.
pub const DISPLAY_MODE_CURRENT: u32 = 1;
/// The host/monitor's preferred mode (virtio-gpu GET_DISPLAY_INFO).
pub const DISPLAY_MODE_PREFERRED: u32 = 2;
/// Most records `display_modes` ever returns.
pub const DISPLAY_MODES_MAX: usize = 16;

/// The linear framebuffer mapped into a process by `fb_map`.
#[repr(C)]
#[derive(Debug, Clone, Copy)]
pub struct FbMap {
    pub ptr: u64, // user virtual base of the mapped framebuffer
    pub width: u32,
    pub height: u32,
    pub pitch: u32, // bytes per scanline
    pub bpp: u32,
}
static_assert_size!(FbMap, 24);

impl FbMap {
    pub const fn zeroed() -> Self {
        FbMap { ptr: 0, width: 0, height: 0, pitch: 0, bpp: 0 }
    }
}

/// A shared-memory segment mapped into a process by `shm_attach`.
#[repr(C)]
#[derive(Debug, Clone, Copy)]
pub struct ShmMap {
    pub ptr: u64,  // user virtual base of the mapped segment
    pub id: u64,   // segment id (for detach)
    pub size: u64, // mapped size in bytes
}
static_assert_size!(ShmMap, 24);

impl ShmMap {
    pub const fn zeroed() -> Self {
        ShmMap { ptr: 0, id: 0, size: 0 }
    }
}

/// Battery presence, returned by `battery_info`. There is no live
/// percentage/charging field: this kernel detects only the ACPI SBST static
/// table (see `drivers::battery` for exactly what that does and doesn't
/// cover) — reading a real charge level needs an AML interpreter this kernel
/// doesn't have. `present == 0` means "no battery" (the correct answer on
/// this kernel's real target, QEMU's default machine types).
#[repr(C)]
#[derive(Debug, Clone, Copy)]
pub struct BatteryInfo {
    pub present: u32,
}
static_assert_size!(BatteryInfo, 4);

impl BatteryInfo {
    pub const fn zeroed() -> Self {
        BatteryInfo { present: 0 }
    }
}

/// Run state + pending-byte report for a captured terminal job (`term_poll`).
#[repr(C)]
#[derive(Debug, Clone, Copy)]
pub struct TermStatus {
    pub alive: u32,     // 1 = still running, 0 = exited (or unknown job)
    pub exit_code: i32, // valid once alive == 0
    pub dropped: u64,   // total output bytes dropped to the cap (truncation hint)
}
static_assert_size!(TermStatus, 16);

impl TermStatus {
    pub const fn zeroed() -> Self {
        TermStatus { alive: 0, exit_code: 0, dropped: 0 }
    }
}

/// One keyboard event from `kbd_events` (syscall 244): a key went down or up,
/// with the modifier state at that moment and — for a key-down — the bytes the
/// legacy `kbd_poll` byte stream would have produced for it (UTF-8 for a
/// printable char, an xterm escape sequence for a navigation key, empty for a
/// key with no text such as F11 or Super). Lets the window manager intercept
/// global shortcuts (Alt+Tab, Super, Alt+F4 …) before forwarding the bytes.
#[repr(C)]
#[derive(Debug, Clone, Copy)]
pub struct KeyEvent {
    pub code: u8,  // KEY_* (layout-independent physical key; 0 = other)
    pub flags: u8, // KEYF_DOWN
    pub mods: u8,  // KMOD_* held when the event happened
    pub len: u8,   // valid bytes in `bytes`
    pub ch: u32,   // decoded Unicode scalar (0 = none)
    pub bytes: [u8; 8],
}
static_assert_size!(KeyEvent, 16);

impl KeyEvent {
    pub const fn zeroed() -> Self {
        KeyEvent { code: 0, flags: 0, mods: 0, len: 0, ch: 0, bytes: [0; 8] }
    }
    pub fn down(&self) -> bool {
        self.flags & KEYF_DOWN != 0
    }
    pub fn text(&self) -> &[u8] {
        &self.bytes[..(self.len as usize).min(8)]
    }
}

pub const KEYF_DOWN: u8 = 1;

pub const KMOD_SHIFT: u8 = 1;
pub const KMOD_CTRL: u8 = 2;
pub const KMOD_ALT: u8 = 4;
pub const KMOD_SUPER: u8 = 8;
pub const KMOD_ALTGR: u8 = 16;
pub const KMOD_CAPS: u8 = 32;

// Layout-independent key codes (physical keys; letters are their US-QWERTY
// position, so Super+1 is the same key on AZERTY).
pub const KEY_OTHER: u8 = 0;
pub const KEY_ESC: u8 = 1;
pub const KEY_TAB: u8 = 2;
pub const KEY_ENTER: u8 = 3;
pub const KEY_BACKSPACE: u8 = 4;
pub const KEY_UP: u8 = 5;
pub const KEY_DOWN: u8 = 6;
pub const KEY_LEFT: u8 = 7;
pub const KEY_RIGHT: u8 = 8;
pub const KEY_SPACE: u8 = 9;
pub const KEY_F1: u8 = 11; // F1..F12 = 11..22
pub const KEY_F4: u8 = 14;
pub const KEY_F11: u8 = 21;
pub const KEY_F12: u8 = 22;
pub const KEY_0: u8 = 30; // digit row 0..9 = 30..39
pub const KEY_1: u8 = 31;
pub const KEY_SHIFT: u8 = 40;
pub const KEY_CTRL: u8 = 41;
pub const KEY_ALT: u8 = 42;
pub const KEY_SUPER: u8 = 43;
pub const KEY_ALTGR: u8 = 44;
pub const KEY_DELETE: u8 = 45;
pub const KEY_HOME: u8 = 46;
pub const KEY_END: u8 = 47;
pub const KEY_PGUP: u8 = 48;
pub const KEY_PGDN: u8 = 49;
pub const KEY_INSERT: u8 = 50;
pub const KEY_MENU: u8 = 51;
pub const KEY_PRINT: u8 = 52; // Print Screen (set-1 E0 37)
pub const KEY_A: u8 = 65; // letters A..Z = 65..90 (QWERTY position)

// Keyboard layouts for `kbd_set_layout` (syscall 245).
pub const KBD_LAYOUT_US: u8 = 0;
pub const KBD_LAYOUT_UK: u8 = 1;
pub const KBD_LAYOUT_FR: u8 = 2; // AZERTY
pub const KBD_LAYOUT_DE: u8 = 3; // QWERTZ
pub const KBD_LAYOUT_AR: u8 = 4; // Arabic (101) on a US base
pub const KBD_LAYOUT_DVORAK: u8 = 5;
pub const KBD_LAYOUT_COLEMAK: u8 = 6;
pub const KBD_LAYOUT_COUNT: u8 = 7;
/// Short display names, indexed by layout id.
pub const KBD_LAYOUT_NAMES: [&str; KBD_LAYOUT_COUNT as usize] =
    ["English (US)", "English (UK)", "French (AZERTY)", "German (QWERTZ)", "Arabic", "Dvorak", "Colemak"];
