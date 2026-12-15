//! Keyboard decoding for Files.
//!
//! The compositor forwards each keystroke byte in its own KEY message, so an
//! xterm escape sequence (`ESC [ A`, `ESC [ 1 ; 2 B`, `ESC [ 3 ~`) is split
//! across several messages. [`KeyParser`] is a small VT state machine kept in
//! the app state between messages that reassembles them into [`KeyEv`]s.
//!
//! Byte sources (kernel `drivers/keyboard.rs` + pc_keyboard Us104 layout):
//!   - Enter → 10, Backspace → 8, Tab → 9, Escape → 27 (alone), Delete → 127
//!   - Ctrl+letter → 1..=26 (Ctrl+A = 1, Ctrl+C = 3, Ctrl+V = 22, Ctrl+X = 24)
//!   - arrows / Home / End / PgUp / PgDn → CSI sequences, carrying the xterm
//!     modifier parameter when Shift/Ctrl/Alt are held (`ESC[1;2A` = Shift+Up)
//!   - F-keys are not delivered at all (so Rename is Ctrl+R, not F2).
//!
//! A lone Escape is indistinguishable from the start of a sequence until the
//! next byte (or its absence) — [`KeyParser::flush`] emits it after a short
//! idle timeout.

use alloc::vec::Vec;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Key {
    Char(u8),
    Enter,
    Backspace,
    Delete,
    Tab,
    Escape,
    Up,
    Down,
    Left,
    Right,
    Home,
    End,
    PageUp,
    PageDown,
    /// Ctrl+letter, as the lowercase letter (`b'c'` for Ctrl+C).
    Ctrl(u8),
    /// Function key F1..F12.
    F(u8),
    /// A printable non-ASCII character (search typing in any language).
    Text(char),
}

#[derive(Clone, Copy, Debug)]
pub struct KeyEv {
    pub key: Key,
    pub shift: bool,
    pub ctrl: bool,
    pub alt: bool,
}

impl KeyEv {
    fn plain(key: Key) -> KeyEv { KeyEv { key, shift: false, ctrl: false, alt: false } }
}

/// In a right-to-left layout Left / Right swap, so arrows follow the screen
/// (grid order, history, menu bar, and up / into folders in the list views).
pub fn mirrored(mut ev: KeyEv) -> KeyEv {
    if mikro_gui::i18n::is_rtl() {
        ev.key = match ev.key {
            Key::Left => Key::Right,
            Key::Right => Key::Left,
            k => k,
        };
    }
    ev
}

/// A KEYEV key-down (registered with `REG_KEY_EVENTS`: real key codes, F-keys,
/// modifiers) as a [`KeyEv`]. None for key-ups and bare modifiers.
pub fn from_keyev(ev: &mikro_gui::sys::KeyEvent) -> Option<KeyEv> {
    use mikro_gui::sys as a;
    if !ev.down() {
        return None;
    }
    let ctrl = ev.mods & a::KMOD_CTRL != 0;
    let shift = ev.mods & a::KMOD_SHIFT != 0;
    let alt = ev.mods & a::KMOD_ALT != 0;
    let key = match ev.code {
        a::KEY_ESC => Key::Escape,
        a::KEY_TAB => Key::Tab,
        a::KEY_ENTER => Key::Enter,
        a::KEY_BACKSPACE => Key::Backspace,
        a::KEY_DELETE => Key::Delete,
        a::KEY_UP => Key::Up,
        a::KEY_DOWN => Key::Down,
        a::KEY_LEFT => Key::Left,
        a::KEY_RIGHT => Key::Right,
        a::KEY_HOME => Key::Home,
        a::KEY_END => Key::End,
        a::KEY_PGUP => Key::PageUp,
        a::KEY_PGDN => Key::PageDown,
        a::KEY_SPACE => Key::Char(b' '),
        a::KEY_SHIFT | a::KEY_CTRL | a::KEY_ALT | a::KEY_SUPER | a::KEY_ALTGR => return None,
        c if (a::KEY_F1..a::KEY_F1 + 12).contains(&c) => Key::F(c - a::KEY_F1 + 1),
        c if ctrl && (a::KEY_A..a::KEY_A + 26).contains(&c) => Key::Ctrl(b'a' + (c - a::KEY_A)),
        c if ctrl && (a::KEY_0..a::KEY_0 + 10).contains(&c) => Key::Char(b'0' + (c - a::KEY_0)),
        _ => match char::from_u32(ev.ch) {
            Some(c) if c.is_ascii() && (' '..='~').contains(&c) => Key::Char(c as u8),
            Some(c) if !c.is_ascii() && !c.is_control() => Key::Text(c),
            _ => return None,
        },
    };
    Some(KeyEv { key, shift, ctrl, alt })
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Phase {
    Ground,
    Esc,
    Csi,
    Ss3,
}

pub struct KeyParser {
    phase: Phase,
    params: [u8; 12],
    len: usize,
    since: u32,
}

/// Loop ticks a lone ESC waits for a follow-up byte before it counts as Escape.
const ESC_TIMEOUT: u32 = 3;

impl KeyParser {
    pub const fn new() -> KeyParser {
        KeyParser { phase: Phase::Ground, params: [0; 12], len: 0, since: 0 }
    }

    /// Feed one byte; completed key events are appended to `out`.
    pub fn feed(&mut self, b: u8, tick: u32, out: &mut Vec<KeyEv>) {
        match self.phase {
            Phase::Ground => {
                if b == 0x1B {
                    self.phase = Phase::Esc;
                    self.since = tick;
                } else if let Some(k) = plain_byte(b) {
                    out.push(KeyEv::plain(k));
                }
            }
            Phase::Esc => match b {
                b'[' => { self.phase = Phase::Csi; self.len = 0; self.since = tick; }
                b'O' => { self.phase = Phase::Ss3; self.since = tick; }
                0x1B => { out.push(KeyEv::plain(Key::Escape)); self.since = tick; }
                _ => {
                    // ESC + key (Alt+key) — deliver both.
                    self.phase = Phase::Ground;
                    out.push(KeyEv::plain(Key::Escape));
                    if let Some(k) = plain_byte(b) { out.push(KeyEv::plain(k)); }
                }
            },
            Phase::Csi => {
                if b.is_ascii_digit() || b == b';' {
                    if self.len < self.params.len() { self.params[self.len] = b; self.len += 1; }
                } else if (0x40..=0x7E).contains(&b) {
                    self.phase = Phase::Ground;
                    if let Some(ev) = self.decode_csi(b) { out.push(ev); }
                } else {
                    self.phase = Phase::Ground; // malformed: drop it
                }
            }
            Phase::Ss3 => {
                self.phase = Phase::Ground;
                let k = match b {
                    b'A' => Some(Key::Up),
                    b'B' => Some(Key::Down),
                    b'C' => Some(Key::Right),
                    b'D' => Some(Key::Left),
                    b'H' => Some(Key::Home),
                    b'F' => Some(Key::End),
                    _ => None,
                };
                if let Some(k) = k { out.push(KeyEv::plain(k)); }
            }
        }
    }

    /// Call once per loop iteration: a pending lone ESC older than the timeout
    /// becomes an Escape key; a half-received sequence that stalled is dropped.
    pub fn flush(&mut self, tick: u32, out: &mut Vec<KeyEv>) {
        let age = tick.wrapping_sub(self.since);
        match self.phase {
            Phase::Esc if age >= ESC_TIMEOUT => {
                self.phase = Phase::Ground;
                out.push(KeyEv::plain(Key::Escape));
            }
            Phase::Csi | Phase::Ss3 if age >= ESC_TIMEOUT * 10 => self.phase = Phase::Ground,
            _ => {}
        }
    }

    pub fn pending(&self) -> bool { self.phase != Phase::Ground }

    fn decode_csi(&self, fin: u8) -> Option<KeyEv> {
        // Params: "p1;p2" — p1 selects the ~-key, p2 is the xterm modifier.
        let mut nums = [0u32; 2];
        let mut have = [false; 2];
        let mut i = 0;
        for &c in &self.params[..self.len] {
            if c == b';' { i += 1; if i >= 2 { break; } continue; }
            nums[i] = nums[i].saturating_mul(10).saturating_add((c - b'0') as u32);
            have[i] = true;
        }
        let p1 = if have[0] { nums[0] } else { 1 };
        let m = if have[1] { nums[1].saturating_sub(1) } else { 0 };
        let key = match fin {
            b'A' => Key::Up,
            b'B' => Key::Down,
            b'C' => Key::Right,
            b'D' => Key::Left,
            b'H' => Key::Home,
            b'F' => Key::End,
            b'~' => match p1 {
                1 | 7 => Key::Home,
                4 | 8 => Key::End,
                3 => Key::Delete,
                5 => Key::PageUp,
                6 => Key::PageDown,
                _ => return None,
            },
            _ => return None,
        };
        Some(KeyEv { key, shift: m & 1 != 0, ctrl: m & 4 != 0, alt: m & 2 != 0 })
    }
}

fn plain_byte(b: u8) -> Option<Key> {
    Some(match b {
        b'\n' | b'\r' => Key::Enter,
        8 => Key::Backspace,
        9 => Key::Tab,
        127 => Key::Delete,
        1..=26 => Key::Ctrl(b'a' + b - 1),
        0x20..=0x7E => Key::Char(b),
        _ => return None,
    })
}
