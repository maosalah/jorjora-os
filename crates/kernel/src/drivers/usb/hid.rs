//! USB HID class support: boot-protocol keyboard/mouse report translation and
//! a minimal report-descriptor parser for absolute pointers (usb-tablet).
//!
//! Keyboards are translated into PS/2 scan-code set 1 bytes and fed through
//! `keyboard::usb_inject_scancodes`, so they reach exactly the same decoder,
//! layout, modifier tracking and stdin/shell routing as the PS/2 keyboard.
//! Boot keyboards report state, not events, so key-down/up is computed by
//! diffing consecutive reports, and typematic repeat is generated in software
//! from the poll tick (USB keyboards never repeat by themselves).

pub const REQ_SET_IDLE: u8 = 0x0A;
pub const REQ_SET_PROTOCOL: u8 = 0x0B;
pub const DESC_HID_REPORT: u8 = 0x22;

pub const SUBCLASS_BOOT: u8 = 1;
pub const PROTOCOL_KEYBOARD: u8 = 1;
pub const PROTOCOL_MOUSE: u8 = 2;

/// Typematic: first repeat after 500 ms, then every 30 ms (in 100 Hz ticks).
const REPEAT_DELAY_TICKS: u64 = 50;
const REPEAT_RATE_TICKS: u64 = 3;

/// Fixed-capacity byte buffer (no heap: filled from the timer-tick poll).
pub struct ScanBuf {
    pub bytes: [u8; 192],
    pub len: usize,
}

impl ScanBuf {
    pub const fn new() -> Self {
        ScanBuf { bytes: [0; 192], len: 0 }
    }
    /// Push one set-1 code (0xE0xx = extended). Drops when full.
    fn push_code(&mut self, code: u16, release: bool) {
        let need = if code & 0xFF00 == 0xE000 { 2 } else { 1 };
        if self.len + need > self.bytes.len() {
            return;
        }
        if need == 2 {
            self.bytes[self.len] = 0xE0;
            self.len += 1;
        }
        self.bytes[self.len] = (code as u8) | if release { 0x80 } else { 0 };
        self.len += 1;
    }
    pub fn as_slice(&self) -> &[u8] {
        &self.bytes[..self.len]
    }
    pub fn clear(&mut self) {
        self.len = 0;
    }
}

/// HID keyboard usage (page 0x07) → PS/2 set-1 make code. 0 = unmapped.
fn usage_to_set1(usage: u8) -> u16 {
    const LETTERS: [u8; 26] = [
        0x1E, 0x30, 0x2E, 0x20, 0x12, 0x21, 0x22, 0x23, 0x17, 0x24, 0x25, 0x26, 0x32, // a..m
        0x31, 0x18, 0x19, 0x10, 0x13, 0x1F, 0x14, 0x16, 0x2F, 0x11, 0x2D, 0x15, 0x2C, // n..z
    ];
    match usage {
        0x04..=0x1D => LETTERS[(usage - 0x04) as usize] as u16,
        0x1E..=0x26 => (usage - 0x1E + 0x02) as u16, // 1..9
        0x27 => 0x0B,                                // 0
        0x28 => 0x1C,                                // Enter
        0x29 => 0x01,                                // Esc
        0x2A => 0x0E,                                // Backspace
        0x2B => 0x0F,                                // Tab
        0x2C => 0x39,                                // Space
        0x2D => 0x0C,                                // -
        0x2E => 0x0D,                                // =
        0x2F => 0x1A,                                // [
        0x30 => 0x1B,                                // ]
        0x31 | 0x32 => 0x2B,                         // \ and non-US #
        0x33 => 0x27,                                // ;
        0x34 => 0x28,                                // '
        0x35 => 0x29,                                // `
        0x36 => 0x33,                                // ,
        0x37 => 0x34,                                // .
        0x38 => 0x35,                                // /
        0x39 => 0x3A,                                // Caps Lock
        0x3A..=0x43 => (usage - 0x3A + 0x3B) as u16, // F1..F10
        0x44 => 0x57,                                // F11
        0x45 => 0x58,                                // F12
        0x46 => 0xE037,                              // Print Screen
        0x47 => 0x46,                                // Scroll Lock
        0x48 => 0xE046,                              // Pause/Break (Ctrl+Break form)
        0x49 => 0xE052,                              // Insert
        0x4A => 0xE047,                              // Home
        0x4B => 0xE049,                              // Page Up
        0x4C => 0xE053,                              // Delete
        0x4D => 0xE04F,                              // End
        0x4E => 0xE051,                              // Page Down
        0x4F => 0xE04D,                              // Right
        0x50 => 0xE04B,                              // Left
        0x51 => 0xE050,                              // Down
        0x52 => 0xE048,                              // Up
        0x53 => 0x45,                                // Num Lock
        0x54 => 0xE035,                              // KP /
        0x55 => 0x37,                                // KP *
        0x56 => 0x4A,                                // KP -
        0x57 => 0x4E,                                // KP +
        0x58 => 0xE01C,                              // KP Enter
        0x59 => 0x4F,                                // KP 1
        0x5A => 0x50,                                // KP 2
        0x5B => 0x51,                                // KP 3
        0x5C => 0x4B,                                // KP 4
        0x5D => 0x4C,                                // KP 5
        0x5E => 0x4D,                                // KP 6
        0x5F => 0x47,                                // KP 7
        0x60 => 0x48,                                // KP 8
        0x61 => 0x49,                                // KP 9
        0x62 => 0x52,                                // KP 0
        0x63 => 0x53,                                // KP .
        0x64 => 0x56,                                // non-US \
        0x65 => 0xE05D,                              // Application
        _ => 0,
    }
}

/// Modifier byte bit → set-1 make code (LCtrl, LShift, LAlt, LGUI, RCtrl, RShift, RAlt, RGUI).
const MODIFIER_CODES: [u16; 8] = [0x1D, 0x2A, 0x38, 0xE05B, 0xE01D, 0x36, 0xE038, 0xE05C];

/// Per-keyboard state for report diffing and software key repeat.
pub struct BootKeyboard {
    prev_mods: u8,
    prev_keys: [u8; 6],
    repeat_usage: u8,
    repeat_at: u64,
}

impl BootKeyboard {
    pub const fn new() -> Self {
        BootKeyboard { prev_mods: 0, prev_keys: [0; 6], repeat_usage: 0, repeat_at: 0 }
    }

    /// Translate one 8-byte boot report into make/break codes.
    pub fn on_report(&mut self, rep: &[u8], now: u64, out: &mut ScanBuf) {
        if rep.len() < 3 {
            return;
        }
        let mods = rep[0];
        let mut keys = [0u8; 6];
        for (i, k) in rep[2..].iter().take(6).enumerate() {
            keys[i] = *k;
        }
        // Phantom/rollover state (all slots = ErrorRollOver): keep previous state.
        if keys.iter().any(|&k| k == 0x01) {
            return;
        }

        // Modifiers.
        let changed = mods ^ self.prev_mods;
        for bit in 0..8 {
            if changed & (1 << bit) != 0 {
                out.push_code(MODIFIER_CODES[bit], mods & (1 << bit) == 0);
            }
        }

        // Releases: in the previous report, not in this one.
        for &k in self.prev_keys.iter() {
            if k > 3 && !keys.contains(&k) {
                let code = usage_to_set1(k);
                if code != 0 {
                    out.push_code(code, true);
                }
                if self.repeat_usage == k {
                    self.repeat_usage = 0;
                }
            }
        }
        // Presses: new in this report. The newest press becomes the repeat key.
        for &k in keys.iter() {
            if k > 3 && !self.prev_keys.contains(&k) {
                let code = usage_to_set1(k);
                if code != 0 {
                    out.push_code(code, false);
                    // Caps/Num/Scroll lock never repeat.
                    if !matches!(k, 0x39 | 0x47 | 0x53) {
                        self.repeat_usage = k;
                        self.repeat_at = now + REPEAT_DELAY_TICKS;
                    }
                }
            }
        }
        self.prev_mods = mods;
        self.prev_keys = keys;
    }

    /// A key is held: typematic repeats are due on future ticks.
    pub fn repeating(&self) -> bool {
        self.repeat_usage != 0
    }

    /// Emit a typematic repeat (make code only, as PS/2 does) when due.
    pub fn on_tick(&mut self, now: u64, out: &mut ScanBuf) {
        if self.repeat_usage == 0 || now < self.repeat_at {
            return;
        }
        let code = usage_to_set1(self.repeat_usage);
        if code != 0 {
            out.push_code(code, false);
        }
        self.repeat_at = now + REPEAT_RATE_TICKS;
    }
}

// ── Report-descriptor parsing (pointer devices in report protocol) ─────────

#[derive(Debug, Clone, Copy, Default)]
pub struct Field {
    pub bit_off: u32,
    pub bits: u32,
    pub logical_min: i32,
    pub logical_max: i32,
    pub absolute: bool,
}

impl Field {
    /// Extract this field from a report body (little-endian bit order).
    pub fn extract(&self, data: &[u8]) -> Option<i32> {
        if self.bits == 0 || self.bits > 32 {
            return None;
        }
        let mut v: u64 = 0;
        for i in 0..self.bits {
            let bit = self.bit_off + i;
            let byte = *data.get((bit / 8) as usize)?;
            if byte & (1 << (bit % 8)) != 0 {
                v |= 1 << i;
            }
        }
        if self.logical_min < 0 && self.bits < 32 && v & (1 << (self.bits - 1)) != 0 {
            v |= !0u64 << self.bits; // sign-extend
        }
        Some(v as i64 as i32)
    }
}

/// Where the interesting fields of a pointer report live.
#[derive(Debug, Clone, Copy, Default)]
pub struct PointerLayout {
    /// Report ID prefix byte (0 = reports carry no ID).
    pub report_id: u8,
    pub buttons: Option<Field>,
    pub x: Option<Field>,
    pub y: Option<Field>,
    pub wheel: Option<Field>,
}

/// Decoded pointer report.
#[derive(Debug, Clone, Copy, Default)]
pub struct PointerReport {
    pub buttons: u8,
    pub x: i32,
    pub y: i32,
    pub wheel: i32,
}

impl PointerLayout {
    /// The fixed boot-protocol mouse layout: buttons, dx, dy, [wheel].
    pub fn boot_mouse() -> Self {
        let rel = |off| Field { bit_off: off, bits: 8, logical_min: -127, logical_max: 127, absolute: false };
        PointerLayout {
            report_id: 0,
            buttons: Some(Field { bit_off: 0, bits: 3, logical_min: 0, logical_max: 1, absolute: true }),
            x: Some(rel(8)),
            y: Some(rel(16)),
            wheel: Some(rel(24)),
        }
    }

    pub fn is_absolute(&self) -> bool {
        self.x.map_or(false, |f| f.absolute)
    }

    /// Parse a HID report descriptor, locating buttons, X, Y and the wheel of
    /// the first report that carries X. Push/pop, long items and multiple
    /// collections are tolerated; unsupported layouts yield `None`.
    pub fn parse(desc: &[u8]) -> Option<Self> {
        let mut layout = PointerLayout::default();
        let mut usage_page: u32 = 0;
        let mut logical_min: i32 = 0;
        let mut logical_max: i32 = 0;
        let mut report_size: u32 = 0;
        let mut report_count: u32 = 0;
        let mut report_id: u8 = 0;
        let mut usages = [0u32; 16];
        let mut n_usages = 0usize;
        let mut usage_min: u32 = 0;
        let mut usage_max: u32 = 0;
        // Bit offsets per report ID (index = ID).
        let mut offsets = [0u32; 256];
        let mut chosen_id: Option<u8> = None;

        let mut i = 0usize;
        while i < desc.len() {
            let prefix = desc[i];
            if prefix == 0xFE {
                // Long item: bDataSize follows.
                let size = *desc.get(i + 1)? as usize;
                i += 3 + size;
                continue;
            }
            let size = match prefix & 0x3 {
                3 => 4,
                s => s as usize,
            };
            if i + 1 + size > desc.len() {
                break;
            }
            let data = &desc[i + 1..i + 1 + size];
            let mut uval: u32 = 0;
            for (k, b) in data.iter().enumerate() {
                uval |= (*b as u32) << (8 * k);
            }
            let sval: i32 = match size {
                1 => data[0] as i8 as i32,
                2 => i16::from_le_bytes([data[0], data[1]]) as i32,
                4 => uval as i32,
                _ => 0,
            };
            let typ = (prefix >> 2) & 0x3;
            let tag = prefix >> 4;
            i += 1 + size;

            match (typ, tag) {
                // ── Global items ──
                (1, 0x0) => usage_page = uval,
                (1, 0x1) => logical_min = sval,
                (1, 0x2) => {
                    // Logical maximum is unsigned when the minimum is non-negative.
                    logical_max = if logical_min >= 0 { uval as i32 } else { sval }
                }
                (1, 0x7) => report_size = uval,
                (1, 0x8) => report_id = uval as u8,
                (1, 0x9) => report_count = uval,
                // ── Local items ──
                (2, 0x0) => {
                    let full = if size == 4 { uval } else { (usage_page << 16) | uval };
                    if n_usages < usages.len() {
                        usages[n_usages] = full;
                        n_usages += 1;
                    }
                }
                (2, 0x1) => usage_min = if size == 4 { uval } else { (usage_page << 16) | uval },
                (2, 0x2) => usage_max = if size == 4 { uval } else { (usage_page << 16) | uval },
                // ── Main items ──
                (0, 0x8) => {
                    // Input.
                    let flags = uval;
                    let constant = flags & 0x1 != 0;
                    let variable = flags & 0x2 != 0;
                    let relative = flags & 0x4 != 0;
                    let base = offsets[report_id as usize];
                    let same_report = chosen_id.map_or(true, |id| id == report_id);
                    if !constant && variable && same_report {
                        for idx in 0..report_count {
                            let usage = if n_usages > 0 {
                                usages[(idx as usize).min(n_usages - 1)]
                            } else if usage_max >= usage_min && usage_min != 0 {
                                (usage_min + idx).min(usage_max)
                            } else {
                                0
                            };
                            let field = Field {
                                bit_off: base + idx * report_size,
                                bits: report_size,
                                logical_min,
                                logical_max,
                                absolute: !relative,
                            };
                            let page = usage >> 16;
                            let id = usage & 0xFFFF;
                            match (page, id) {
                                (0x09, 1) if layout.buttons.is_none() => {
                                    // Treat consecutive button bits as one field.
                                    let count = report_count.min(8);
                                    layout.buttons = Some(Field { bits: count * report_size.max(1), ..field });
                                }
                                (0x01, 0x30) if layout.x.is_none() => {
                                    layout.x = Some(field);
                                    chosen_id = Some(report_id);
                                }
                                (0x01, 0x31) if layout.y.is_none() => layout.y = Some(field),
                                (0x01, 0x38) if layout.wheel.is_none() => layout.wheel = Some(field),
                                _ => {}
                            }
                        }
                    }
                    offsets[report_id as usize] = base + report_size * report_count;
                    n_usages = 0;
                    usage_min = 0;
                    usage_max = 0;
                }
                (0, _) => {
                    // Output/Feature/Collection/End: clear local state.
                    n_usages = 0;
                    usage_min = 0;
                    usage_max = 0;
                }
                _ => {}
            }
        }
        if layout.x.is_none() || layout.y.is_none() {
            return None;
        }
        layout.report_id = chosen_id.unwrap_or(0);
        Some(layout)
    }

    /// Decode one report. Returns `None` for a report with another ID.
    pub fn decode(&self, rep: &[u8]) -> Option<PointerReport> {
        let body = if self.report_id != 0 {
            if rep.first() != Some(&self.report_id) {
                return None;
            }
            &rep[1..]
        } else {
            rep
        };
        let buttons = self.buttons.and_then(|f| f.extract(body)).unwrap_or(0) as u8;
        let x = self.x.and_then(|f| f.extract(body))?;
        let y = self.y.and_then(|f| f.extract(body))?;
        let wheel = self.wheel.and_then(|f| f.extract(body)).unwrap_or(0);
        Some(PointerReport { buttons, x, y, wheel })
    }
}
