//! مشغل لوحة المفاتيح - Keyboard Driver
//! 
//! إدارة مدخلات لوحة المفاتيح
//! Keyboard input management

use pc_keyboard::KeyCode;
use spin::Mutex;
use lazy_static::lazy_static;
use alloc::collections::VecDeque;
use x86_64::instructions::port::Port;

/// حجم طابور المفاتيح
const KEY_BUFFER_SIZE: usize = 256;

/// Capacity of the byte-oriented foreground stdin queue.
const STDIN_QUEUE_SIZE: usize = 1024;

/// طابور المفاتيح
pub struct KeyBuffer {
    buffer: VecDeque<char>,
    special_keys: VecDeque<KeyCode>,
}

impl KeyBuffer {
    /// إنشاء طابور جديد
    pub const fn new() -> Self {
        KeyBuffer {
            buffer: VecDeque::new(),
            special_keys: VecDeque::new(),
        }
    }

    /// إضافة حرف
    pub fn push_char(&mut self, c: char) {
        if self.buffer.len() < KEY_BUFFER_SIZE {
            self.buffer.push_back(c);
        }
    }

    /// إضافة مفتاح خاص
    pub fn push_special(&mut self, key: KeyCode) {
        if self.special_keys.len() < KEY_BUFFER_SIZE {
            self.special_keys.push_back(key);
        }
    }

    /// استخراج حرف
    pub fn pop_char(&mut self) -> Option<char> {
        self.buffer.pop_front()
    }

    /// استخراج مفتاح خاص
    pub fn pop_special(&mut self) -> Option<KeyCode> {
        self.special_keys.pop_front()
    }

    /// التحقق من وجود مدخلات
    pub fn has_input(&self) -> bool {
        !self.buffer.is_empty() || !self.special_keys.is_empty()
    }

    /// مسح الطابور
    pub fn clear(&mut self) {
        self.buffer.clear();
        self.special_keys.clear();
    }
}

lazy_static! {
    /// طابور المفاتيح العام
    pub static ref KEY_BUFFER: Mutex<KeyBuffer> = Mutex::new(KeyBuffer::new());

    /// Byte-oriented stdin queue for the foreground Ring-3 process.
    ///
    /// Keys are encoded here (printable chars as UTF-8, navigation keys as
    /// ANSI escape sequences) so a user program can consume them via
    /// `read(fd=0)` in arrival order.
    pub static ref STDIN_QUEUE: Mutex<VecDeque<u8>> = Mutex::new(VecDeque::new());
}

/// Push an already-decoded printable character onto the foreground stdin queue.
pub fn stdin_push_char(c: char) {
    let mut q = STDIN_QUEUE.lock();
    if q.len() >= STDIN_QUEUE_SIZE {
        return;
    }
    let mut buf = [0u8; 4];
    for b in c.encode_utf8(&mut buf).bytes() {
        q.push_back(b);
    }
}

/// Encode a navigation/special key as the equivalent xterm ANSI escape
/// sequence. When Shift/Ctrl/Alt are held the xterm modifier parameter is
/// included (`ESC[1;2D` = Shift+Left, `ESC[1;5C` = Ctrl+Right, `ESC[3;2~` =
/// Shift+Delete) so the GUI text field can extend a selection / navigate by
/// word. With no modifier the plain legacy form is produced. Returns the
/// sequence length (0 = the key has no byte encoding).
pub fn encode_special(key: KeyCode, out: &mut [u8; 8]) -> usize {
    // `fin` is the CSI final byte; `num != 0` marks the `ESC[<num>~` family.
    let (fin, num): (u8, u8) = match key {
        KeyCode::ArrowUp => (b'A', 0),
        KeyCode::ArrowDown => (b'B', 0),
        KeyCode::ArrowRight => (b'C', 0),
        KeyCode::ArrowLeft => (b'D', 0),
        KeyCode::Home => (b'H', 0),
        KeyCode::End => (b'F', 0),
        KeyCode::Insert => (b'~', 2),
        KeyCode::Delete => (b'~', 3),
        KeyCode::PageUp => (b'~', 5),
        KeyCode::PageDown => (b'~', 6),
        _ => return 0,
    };
    // xterm modifier param: 1 + shift(1) + alt(2) + ctrl(4).
    let mods = get_modifiers();
    let m = 1u8 + mods.shift as u8 + (mods.alt as u8) * 2 + (mods.ctrl as u8) * 4;
    let mut n = 0;
    out[n] = 0x1b; n += 1;
    out[n] = b'['; n += 1;
    if num != 0 {
        out[n] = b'0' + num; n += 1;
        if m > 1 { out[n] = b';'; n += 1; out[n] = b'0' + m; n += 1; }
        out[n] = b'~'; n += 1;
    } else {
        if m > 1 { out[n] = b'1'; n += 1; out[n] = b';'; n += 1; out[n] = b'0' + m; n += 1; }
        out[n] = fin; n += 1;
    }
    n
}

/// Push a navigation/special key onto the foreground stdin queue, encoded as
/// the equivalent xterm ANSI escape sequence (see `encode_special`).
pub fn stdin_push_special(key: KeyCode) {
    let mut seq = [0u8; 8];
    let n = encode_special(key, &mut seq);
    if n == 0 {
        return;
    }
    let mut q = STDIN_QUEUE.lock();
    if q.len() + n > STDIN_QUEUE_SIZE {
        return;
    }
    for &b in &seq[..n] {
        q.push_back(b);
    }
}

/// Drain up to `max` bytes from the foreground stdin queue.
pub fn stdin_drain(max: usize) -> alloc::vec::Vec<u8> {
    let mut q = STDIN_QUEUE.lock();
    let n = core::cmp::min(max, q.len());
    q.drain(..n).collect()
}

/// Discard any pending foreground stdin bytes.
pub fn stdin_clear() {
    STDIN_QUEUE.lock().clear();
}

/// قراءة حرف (حاجب)
pub fn read_char() -> char {
    loop {
        if let Some(c) = KEY_BUFFER.lock().pop_char() {
            return c;
        }
        x86_64::instructions::hlt();
    }
}

/// قراءة حرف (غير حاجب)
pub fn try_read_char() -> Option<char> {
    KEY_BUFFER.lock().pop_char()
}

/// قراءة مفتاح خاص
pub fn try_read_special() -> Option<KeyCode> {
    KEY_BUFFER.lock().pop_special()
}

/// التحقق من وجود مدخلات
pub fn has_input() -> bool {
    KEY_BUFFER.lock().has_input()
}

/// مسح طابور المدخلات
pub fn clear_buffer() {
    KEY_BUFFER.lock().clear();
}

/// مفاتيح التعديل
#[derive(Debug, Clone, Copy, Default)]
pub struct Modifiers {
    pub shift: bool,
    pub ctrl: bool,
    pub alt: bool,
    pub caps_lock: bool,
    pub super_key: bool, // Windows/Meta key
    pub alt_gr: bool,
}

lazy_static! {
    /// حالة مفاتيح التعديل
    pub static ref MODIFIERS: Mutex<Modifiers> = Mutex::new(Modifiers::default());
}

/// تحديث حالة مفتاح التعديل
pub fn update_modifier(key: KeyCode, pressed: bool) {
    let mut mods = MODIFIERS.lock();
    match key {
        KeyCode::LShift | KeyCode::RShift => mods.shift = pressed,
        KeyCode::LControl | KeyCode::RControl => mods.ctrl = pressed,
        KeyCode::LAlt => mods.alt = pressed,
        KeyCode::RAltGr => mods.alt_gr = pressed,
        KeyCode::LWin | KeyCode::RWin => mods.super_key = pressed,
        KeyCode::CapsLock if pressed => mods.caps_lock = !mods.caps_lock,
        _ => {}
    }
}

/// الحصول على حالة مفاتيح التعديل
pub fn get_modifiers() -> Modifiers {
    *MODIFIERS.lock()
}

// ── Typematic (auto-repeat) rate/delay ──────────────────────────────────────
// Unlike the mouse (an "aux" device reached via the 0x64 command port's 0xD4
// prefix), keyboard commands go straight to the data port 0x60.
const PS2_DATA: u16 = 0x60;
const PS2_CMD: u16 = 0x64;

fn wait_write() {
    let mut status = Port::<u8>::new(PS2_CMD);
    for _ in 0..100_000 {
        if unsafe { status.read() } & 0x02 == 0 {
            return;
        }
    }
}
fn wait_read() {
    let mut status = Port::<u8>::new(PS2_CMD);
    for _ in 0..100_000 {
        if unsafe { status.read() } & 0x01 != 0 {
            return;
        }
    }
}

/// Set the keyboard's auto-repeat rate and delay via the standard PS/2 "Set
/// Typematic Rate/Delay" command (0xF3). `rate` 0..31 (0 ≈ 30 Hz fastest, 31 ≈
/// 2 Hz slowest, per the PS/2 spec's fixed table — not linear); `delay` 0..3
/// (0=250ms, 1=500ms, 2=750ms, 3=1000ms before repeat starts).
///
/// Runs with interrupts off: the command byte and its two ACKs travel over
/// the same port 0x60 the keyboard IRQ handler reads on every keystroke, so
/// without that guard a real key press mid-handshake could steal the ACK the
/// IRQ handler was never meant to see (or vice versa) and desync the read.
pub fn set_typematic(rate: u8, delay: u8) {
    let param = ((delay.min(3)) << 5) | rate.min(31);
    x86_64::instructions::interrupts::without_interrupts(|| unsafe {
        wait_write();
        Port::<u8>::new(PS2_DATA).write(0xF3);
        wait_read();
        let _ack: u8 = Port::<u8>::new(PS2_DATA).read();
        wait_write();
        Port::<u8>::new(PS2_DATA).write(param);
        wait_read();
        let _ack2: u8 = Port::<u8>::new(PS2_DATA).read();
    });
}

// ── Key-event path (window manager) ─────────────────────────────────────────
// The byte stream above can't carry modifiers or key-ups (Alt+Tab is just a
// '\t', Super/F11 produce nothing), so the compositor couldn't intercept global
// shortcuts. Once it opts in (first `sys_kbd_events` call) the GUI keyboard
// path pushes `mikro_abi::KeyEvent` records here instead: physical key code,
// down/up, the modifier state, and the bytes the key would have produced.

use core::sync::atomic::{AtomicBool, AtomicU8, Ordering};
use mikro_abi::KeyEvent;

const KEY_EVENT_QUEUE_SIZE: usize = 256;

lazy_static! {
    static ref KEY_EVENTS: Mutex<VecDeque<KeyEvent>> = Mutex::new(VecDeque::new());
}

/// Set once the compositor drains `kbd_events`; GUI keys then go to the event
/// queue only (never to both, or every key would be delivered twice).
static EVENT_MODE: AtomicBool = AtomicBool::new(false);

pub fn event_mode() -> bool {
    EVENT_MODE.load(Ordering::Relaxed)
}

/// Opt the GUI keyboard path into events (idempotent).
pub fn enable_event_mode() {
    if !EVENT_MODE.swap(true, Ordering::Relaxed) {
        // Anything typed before the switch already sits in the byte queue for
        // `kbd_poll`; drop it so it isn't replayed later to a foreground app.
        stdin_clear();
    }
}

/// The current modifier state as `KMOD_*` bits.
pub fn kmod_bits() -> u8 {
    let m = get_modifiers();
    (m.shift as u8) * mikro_abi::KMOD_SHIFT
        | (m.ctrl as u8) * mikro_abi::KMOD_CTRL
        | (m.alt as u8) * mikro_abi::KMOD_ALT
        | (m.super_key as u8) * mikro_abi::KMOD_SUPER
        | (m.alt_gr as u8) * mikro_abi::KMOD_ALTGR
        | (m.caps_lock as u8) * mikro_abi::KMOD_CAPS
}

/// Map a pc_keyboard `KeyCode` to the stable, layout-independent `KEY_*` code.
pub fn key_code_of(k: KeyCode) -> u8 {
    use mikro_abi as a;
    use KeyCode::*;
    match k {
        Escape => a::KEY_ESC,
        Tab => a::KEY_TAB,
        Return | NumpadEnter => a::KEY_ENTER,
        Backspace => a::KEY_BACKSPACE,
        ArrowUp => a::KEY_UP,
        ArrowDown => a::KEY_DOWN,
        ArrowLeft => a::KEY_LEFT,
        ArrowRight => a::KEY_RIGHT,
        Spacebar => a::KEY_SPACE,
        F1 => a::KEY_F1,
        F2 => a::KEY_F1 + 1,
        F3 => a::KEY_F1 + 2,
        F4 => a::KEY_F1 + 3,
        F5 => a::KEY_F1 + 4,
        F6 => a::KEY_F1 + 5,
        F7 => a::KEY_F1 + 6,
        F8 => a::KEY_F1 + 7,
        F9 => a::KEY_F1 + 8,
        F10 => a::KEY_F1 + 9,
        F11 => a::KEY_F1 + 10,
        F12 => a::KEY_F1 + 11,
        Key0 => a::KEY_0,
        Key1 => a::KEY_0 + 1,
        Key2 => a::KEY_0 + 2,
        Key3 => a::KEY_0 + 3,
        Key4 => a::KEY_0 + 4,
        Key5 => a::KEY_0 + 5,
        Key6 => a::KEY_0 + 6,
        Key7 => a::KEY_0 + 7,
        Key8 => a::KEY_0 + 8,
        Key9 => a::KEY_0 + 9,
        LShift | RShift => a::KEY_SHIFT,
        LControl | RControl => a::KEY_CTRL,
        LAlt => a::KEY_ALT,
        RAltGr => a::KEY_ALTGR,
        LWin | RWin => a::KEY_SUPER,
        Apps => a::KEY_MENU,
        PrintScreen => a::KEY_PRINT,
        Delete => a::KEY_DELETE,
        Home => a::KEY_HOME,
        End => a::KEY_END,
        PageUp => a::KEY_PGUP,
        PageDown => a::KEY_PGDN,
        Insert => a::KEY_INSERT,
        A => a::KEY_A,
        B => a::KEY_A + 1,
        C => a::KEY_A + 2,
        D => a::KEY_A + 3,
        E => a::KEY_A + 4,
        F => a::KEY_A + 5,
        G => a::KEY_A + 6,
        H => a::KEY_A + 7,
        I => a::KEY_A + 8,
        J => a::KEY_A + 9,
        K => a::KEY_A + 10,
        L => a::KEY_A + 11,
        M => a::KEY_A + 12,
        N => a::KEY_A + 13,
        O => a::KEY_A + 14,
        P => a::KEY_A + 15,
        Q => a::KEY_A + 16,
        R => a::KEY_A + 17,
        S => a::KEY_A + 18,
        T => a::KEY_A + 19,
        U => a::KEY_A + 20,
        V => a::KEY_A + 21,
        W => a::KEY_A + 22,
        X => a::KEY_A + 23,
        Y => a::KEY_A + 24,
        Z => a::KEY_A + 25,
        _ => a::KEY_OTHER,
    }
}

/// Queue one key event (called from the keyboard IRQ). `decoded` is what
/// pc_keyboard produced for a key-down (None for key-ups / pure modifiers).
pub fn push_key_event(code: KeyCode, down: bool, decoded: Option<pc_keyboard::DecodedKey>) {
    let mut ev = KeyEvent::zeroed();
    ev.code = key_code_of(code);
    ev.flags = if down { mikro_abi::KEYF_DOWN } else { 0 };
    ev.mods = kmod_bits();
    match decoded {
        Some(pc_keyboard::DecodedKey::Unicode(c)) => {
            ev.ch = c as u32;
            let mut tmp = [0u8; 4];
            let s = c.encode_utf8(&mut tmp);
            ev.bytes[..s.len()].copy_from_slice(s.as_bytes());
            ev.len = s.len() as u8;
        }
        Some(pc_keyboard::DecodedKey::RawKey(k)) => {
            ev.len = encode_special(k, &mut ev.bytes) as u8;
        }
        None => {}
    }
    // A key-up of an unmapped key carries nothing useful.
    if !down && ev.code == mikro_abi::KEY_OTHER {
        return;
    }
    let mut q = KEY_EVENTS.lock();
    if q.len() < KEY_EVENT_QUEUE_SIZE {
        q.push_back(ev);
    }
}

/// Drain up to `max` queued key events.
pub fn drain_key_events(max: usize) -> alloc::vec::Vec<KeyEvent> {
    let mut q = KEY_EVENTS.lock();
    let n = core::cmp::min(max, q.len());
    q.drain(..n).collect()
}

// ── Runtime-selectable keyboard layout ──────────────────────────────────────
// pc_keyboard bakes the layout into `Keyboard<L, _>`'s type; `DynLayout` is a
// zero-sized layout that dispatches on an atomic id, so the IRQ handler's one
// static decoder can switch layouts live (`sys_kbd_set_layout`).

static LAYOUT: AtomicU8 = AtomicU8::new(mikro_abi::KBD_LAYOUT_US);

pub fn set_layout(id: u8) -> bool {
    if id >= mikro_abi::KBD_LAYOUT_COUNT {
        return false;
    }
    LAYOUT.store(id, Ordering::Relaxed);
    true
}

pub fn layout() -> u8 {
    LAYOUT.load(Ordering::Relaxed)
}

pub struct DynLayout;

impl pc_keyboard::KeyboardLayout for DynLayout {
    fn map_keycode(
        &self,
        keycode: KeyCode,
        modifiers: &pc_keyboard::Modifiers,
        handle_ctrl: pc_keyboard::HandleControl,
    ) -> pc_keyboard::DecodedKey {
        use pc_keyboard::layouts;
        // pc_keyboard's set-1 decoder reports the US backslash key (0x2B) as
        // `Oem7`, which its US-based layouts leave unmapped — so `\` and `|`
        // could never be typed (no shell pipes). Map it for those layouts.
        let us_based = !matches!(
            layout(),
            mikro_abi::KBD_LAYOUT_UK | mikro_abi::KBD_LAYOUT_FR | mikro_abi::KBD_LAYOUT_DE
        );
        if us_based && keycode == KeyCode::Oem7 && !modifiers.is_ctrl() {
            return pc_keyboard::DecodedKey::Unicode(if modifiers.is_shifted() { '|' } else { '\\' });
        }
        match layout() {
            mikro_abi::KBD_LAYOUT_UK => layouts::Uk105Key.map_keycode(keycode, modifiers, handle_ctrl),
            mikro_abi::KBD_LAYOUT_FR => layouts::Azerty.map_keycode(keycode, modifiers, handle_ctrl),
            mikro_abi::KBD_LAYOUT_DE => layouts::De105Key.map_keycode(keycode, modifiers, handle_ctrl),
            mikro_abi::KBD_LAYOUT_DVORAK => layouts::Dvorak104Key.map_keycode(keycode, modifiers, handle_ctrl),
            mikro_abi::KBD_LAYOUT_COLEMAK => layouts::Colemak.map_keycode(keycode, modifiers, handle_ctrl),
            mikro_abi::KBD_LAYOUT_AR => {
                // Arabic (101): unshifted letter/punctuation keys produce Arabic
                // letters; Shift, Ctrl (so Ctrl+C etc. still work) and every
                // other key fall back to the US base layout.
                if !modifiers.is_shifted() && !modifiers.is_ctrl() {
                    if let Some(c) = arabic_char(keycode) {
                        return pc_keyboard::DecodedKey::Unicode(c);
                    }
                }
                layouts::Us104Key.map_keycode(keycode, modifiers, handle_ctrl)
            }
            _ => layouts::Us104Key.map_keycode(keycode, modifiers, handle_ctrl),
        }
    }
}

/// Unshifted Arabic (101) layout, by US-QWERTY physical key.
fn arabic_char(k: KeyCode) -> Option<char> {
    use KeyCode::*;
    Some(match k {
        Oem8 => 'ذ',
        Q => 'ض',
        W => 'ص',
        E => 'ث',
        R => 'ق',
        T => 'ف',
        Y => 'غ',
        U => 'ع',
        I => 'ه',
        O => 'خ',
        P => 'ح',
        Oem4 => 'ج',
        Oem6 => 'د',
        A => 'ش',
        S => 'س',
        D => 'ي',
        F => 'ب',
        G => 'ل',
        H => 'ا',
        J => 'ت',
        K => 'ن',
        L => 'م',
        Oem1 => 'ك',
        Oem3 => 'ط',
        Z => 'ئ',
        X => 'ء',
        C => 'ؤ',
        V => 'ر',
        B => '\u{FEFB}', // لا ligature (one key → one scalar)
        N => 'ى',
        M => 'ة',
        OemComma => 'و',
        OemPeriod => 'ز',
        Oem2 => 'ظ',
        _ => return None,
    })
}

// ── USB HID keyboard injection ──────────────────────────────────────────────
// `drivers::xhci` translates USB boot-keyboard reports into PS/2 scan-code set 1
// bytes (see `drivers::usb::hid`) and feeds them here. They go through their own
// set-1 decoder (so a USB multi-byte sequence never interleaves with a PS/2 one)
// and then the same layout, modifier tracking and event/stdin/shell routing as
// the IRQ1 handler in `kernel::interrupts` (keep the two in step).

lazy_static! {
    static ref USB_DECODER: Mutex<pc_keyboard::Keyboard<DynLayout, pc_keyboard::ScancodeSet1>> =
        Mutex::new(pc_keyboard::Keyboard::new(
            pc_keyboard::ScancodeSet1::new(),
            DynLayout,
            pc_keyboard::HandleControl::MapLettersToUnicode,
        ));
}

/// True when injected input can be delivered right now without spinning on a
/// lock the interrupted code may hold (the caller runs from the timer tick).
/// When false the caller keeps the bytes and retries on a later tick.
pub fn usb_inject_ready() -> bool {
    !STDIN_QUEUE.is_locked() && !MODIFIERS.is_locked() && !USB_DECODER.is_locked() && !KEY_EVENTS.is_locked()
}

/// Feed PS/2 set-1 scancode bytes produced from a USB keyboard.
pub fn usb_inject_scancodes(bytes: &[u8]) {
    use pc_keyboard::{DecodedKey, KeyState};
    for &sc in bytes {
        let mut raw_event: Option<(KeyCode, bool)> = None;
        let decoded = {
            let mut kb = USB_DECODER.lock();
            match kb.add_byte(sc) {
                Ok(Some(ev)) => {
                    let pressed = matches!(ev.state, KeyState::Down | KeyState::SingleShot);
                    update_modifier(ev.code, pressed);
                    raw_event = Some((ev.code, pressed));
                    kb.process_keyevent(ev)
                }
                _ => None,
            }
        };

        if crate::shell::command_active() {
            if let Some(DecodedKey::Unicode(c)) = decoded {
                if c == '\u{0003}' {
                    crate::shell::request_interrupt();
                } else {
                    stdin_push_char(c);
                }
            }
            continue;
        }
        let gfx = crate::drivers::mouse::is_graphics_owned();
        let to_gui = crate::shell::foreground_pid().is_some() || gfx;
        if to_gui && gfx && event_mode() {
            if let Some((code, down)) = raw_event {
                push_key_event(code, down, if down { decoded } else { None });
                crate::kernel::scheduler::wake_io_queue("kbd", 8);
            }
            continue;
        }
        let Some(key) = decoded else { continue };
        match (to_gui, key) {
            (true, DecodedKey::Unicode(c)) => stdin_push_char(c),
            (true, DecodedKey::RawKey(k)) => stdin_push_special(k),
            (false, DecodedKey::Unicode(c)) => crate::shell::handle_key(c),
            (false, DecodedKey::RawKey(k)) => crate::shell::handle_special_key(k),
        }
        crate::kernel::scheduler::wake_io_queue("kbd", 8);
    }
}
